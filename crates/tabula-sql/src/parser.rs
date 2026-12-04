//! Fault-tolerant SQL parser producing a simplified AST with byte spans.
//!
//! Designed for editor features: formatter, inspections, navigation, refactor,
//! parameter extraction, and completion. Never panics on incomplete SQL.
//!
//! Every query block (the statement itself, each CTE body, each subquery and
//! each `UNION` branch) gets its own [`Scope`]; table and column references
//! record the scope they appear in so name resolution can follow SQL scoping
//! rules (inner scopes see outer tables, not the other way round).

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
    /// Explicit column list: `WITH c(a, b) AS (...)`.
    pub columns: Vec<String>,
    pub span: Range<usize>,
    /// Scope the `WITH` belongs to; the CTE is visible there and in its descendants.
    pub scope: usize,
    /// Scope of the CTE body, if it has one.
    pub body_scope: Option<usize>,
}

/// What a [`TableRef`] points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableRefKind {
    /// A catalog table or view.
    Table,
    /// A CTE defined by an enclosing `WITH`.
    Cte,
    /// A subquery in `FROM`; the payload is the subquery's scope.
    Derived(usize),
    /// A set-returning function call (`generate_series(1, 3) g`).
    Function,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub schema: Option<String>,
    pub schema_span: Option<Range<usize>>,
    pub table: String,
    pub table_span: Range<usize>,
    pub alias: Option<String>,
    pub alias_span: Option<Range<usize>>,
    /// True for CTE references and derived tables (anything that is not looked
    /// up in the catalog by name, except table functions).
    pub is_cte: bool,
    pub span: Range<usize>,
    /// Scope the reference belongs to (index into [`ParsedStatement::scopes`]).
    pub scope: usize,
    pub kind: TableRefKind,
}

impl TableRef {
    /// The name the table is referred to by in the query: the alias, else the table name.
    pub fn exposed_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.table)
    }

    /// Byte span of [`Self::exposed_name`].
    pub fn exposed_span(&self) -> &Range<usize> {
        self.alias_span.as_ref().unwrap_or(&self.table_span)
    }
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
    /// Scope the reference belongs to (index into [`ParsedStatement::scopes`]).
    pub scope: usize,
    /// Clause of its scope the reference appears in.
    pub clause: ClauseKind,
    /// The left-hand side of an assignment (`UPDATE t SET x = ...`).
    pub is_assignment_target: bool,
}

/// One query block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub parent: Option<usize>,
    pub span: Range<usize>,
    /// Leading keyword of the block, uppercased (`SELECT`, `UPDATE`...).
    pub keyword: String,
    /// Names of the select-list outputs, as far as they are known.
    pub output_columns: Vec<String>,
    /// False when some output cannot be named (`*`, unnamed expressions).
    pub output_complete: bool,
    /// Select-list aliases (`expr AS name`, `expr name`).
    pub column_aliases: Vec<String>,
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
    /// Every CTE, including ones nested in subqueries.
    pub ctes: Vec<CteDef>,
    /// Clauses of the top-level query block.
    pub clauses: Vec<Clause>,
    /// Table references of every scope.
    pub table_refs: Vec<TableRef>,
    /// Column references of every scope.
    pub column_refs: Vec<ColumnRef>,
    pub params: Vec<ParamRef>,
    pub errors: Vec<SyntaxError>,
    /// The top-level statement has a `WHERE` (not counting subqueries).
    pub has_where: bool,
    /// The top-level statement is an `UPDATE` or `DELETE`.
    pub is_update_or_delete: bool,
    pub is_insert_select: bool,
    /// Query blocks; scope 0 is the statement itself.
    pub scopes: Vec<Scope>,
}

impl ParsedStatement {
    /// `scope` followed by its ancestors.
    pub fn scope_chain(&self, scope: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut cur = Some(scope);
        while let Some(s) = cur {
            if s >= self.scopes.len() || out.contains(&s) {
                break;
            }
            out.push(s);
            cur = self.scopes[s].parent;
        }
        out
    }

    /// Table references that belong directly to `scope`.
    pub fn tables_in_scope(&self, scope: usize) -> impl Iterator<Item = &TableRef> {
        self.table_refs.iter().filter(move |t| t.scope == scope)
    }

    /// The table a qualifier (`q` in `q.col`) refers to, seen from `scope`.
    pub fn resolve_qualifier(&self, scope: usize, qualifier: &str) -> Option<&TableRef> {
        self.scope_chain(scope).into_iter().find_map(|s| {
            self.tables_in_scope(s)
                .find(|t| t.exposed_name().eq_ignore_ascii_case(qualifier))
        })
    }

    /// The CTE a [`TableRefKind::Cte`] reference points to.
    pub fn cte_for(&self, tref: &TableRef) -> Option<&CteDef> {
        if tref.kind != TableRefKind::Cte {
            return None;
        }
        self.visible_cte(tref.scope, &tref.table)
    }

    fn visible_cte(&self, scope: usize, name: &str) -> Option<&CteDef> {
        self.scope_chain(scope).into_iter().find_map(|s| {
            self.ctes
                .iter()
                .rev()
                .find(|c| c.scope == s && c.name.eq_ignore_ascii_case(name))
        })
    }

    /// Columns produced by a CTE or derived table, when they are all known.
    /// `None` for catalog tables (look them up in the catalog) and table functions.
    pub fn source_columns(&self, tref: &TableRef) -> Option<Vec<String>> {
        let body = match tref.kind {
            TableRefKind::Cte => {
                let cte = self.cte_for(tref)?;
                if !cte.columns.is_empty() {
                    return Some(cte.columns.clone());
                }
                cte.body_scope?
            }
            TableRefKind::Derived(s) => s,
            TableRefKind::Table | TableRefKind::Function => return None,
        };
        let scope = self.scopes.get(body)?;
        scope.output_complete.then(|| scope.output_columns.clone())
    }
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
        scopes: vec![Scope {
            parent: None,
            span: 0..sql.len(),
            keyword: String::new(),
            output_columns: Vec::new(),
            output_complete: true,
            column_aliases: Vec::new(),
        }],
    };

    if tokens.is_empty() {
        return stmt;
    }

    // Check balanced parentheses
    let mut paren_stack: Vec<Range<usize>> = Vec::new();
    for tok in &tokens {
        match (tok.kind, tok.text(sql)) {
            (TokenKind::Punct, "(") => paren_stack.push(tok.range.clone()),
            (TokenKind::Punct, ")") if paren_stack.pop().is_none() => {
                stmt.errors.push(SyntaxError {
                    message: "Unmatched closing parenthesis ')'".to_string(),
                    span: tok.range.clone(),
                });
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

    let mut p = Parser {
        sql,
        toks: &tokens,
        out: stmt,
    };
    p.walk_query(0, tokens.len(), 0, true);
    p.out
}

/// How a table list is being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TableMode {
    /// `FROM`, `JOIN`, `USING` (DELETE), `UPDATE`.
    From,
    /// `INSERT INTO t [AS a] (cols)`: no bare alias, no function call.
    Insert,
}

/// Walker state for one query block.
struct BlockState {
    scope: usize,
    is_root: bool,
    main: String,
    stmt_start: usize,
    clause: ClauseKind,
    /// Token index where the current select item starts.
    item_start: Option<usize>,
    /// Token index of the current select item's alias.
    item_alias: Option<usize>,
    /// Next token starts a `SET` assignment.
    set_item_start: bool,
    /// Skip the next parenthesized group (`JOIN ... USING (cols)`).
    skip_next_paren: bool,
}

struct Parser<'a> {
    sql: &'a str,
    toks: &'a [Token],
    out: ParsedStatement,
}

impl Parser<'_> {
    fn text(&self, i: usize) -> &str {
        self.toks.get(i).map(|t| t.text(self.sql)).unwrap_or("")
    }

    fn is_word(&self, i: usize, w: &str) -> bool {
        self.toks.get(i).is_some_and(|t| t.is_word(self.sql, w))
    }

    fn is_any_word(&self, i: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.is_word(i, w))
    }

    fn upper_word(&self, i: usize) -> Option<String> {
        let t = self.toks.get(i)?;
        (t.kind == TokenKind::Word).then(|| t.text(self.sql).to_ascii_uppercase())
    }

    fn is_punct(&self, i: usize, p: &str) -> bool {
        self.toks
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Punct && t.text(self.sql) == p)
    }

    fn is_ident(&self, i: usize) -> bool {
        self.toks.get(i).is_some_and(is_ident_token)
    }

    /// Identifier that may name a table, alias or column: not a number and,
    /// when unquoted, not a keyword.
    fn is_name(&self, i: usize) -> bool {
        match self.toks.get(i) {
            Some(t) if t.kind == TokenKind::QuotedIdent => true,
            Some(t) if t.kind == TokenKind::Word => {
                let upper = t.text(self.sql).to_ascii_uppercase();
                !is_number_token(t, self.sql) && !is_reserved(&upper)
            }
            _ => false,
        }
    }

    /// Previous token directly touches token `i` and is one of `chars`
    /// (`:name`, `@var`, `$1`, `${v}`, `x::type`).
    fn glued_after(&self, i: usize, chars: &[&str]) -> bool {
        i > 0
            && self.toks[i - 1].kind == TokenKind::Punct
            && self.toks[i - 1].range.end == self.toks[i].range.start
            && chars.contains(&self.text(i - 1))
    }

    /// Index of the `)` matching the `(` at `open`, or `hi` when unclosed.
    fn matching(&self, open: usize, hi: usize) -> usize {
        let mut depth = 0usize;
        for j in open..hi {
            if self.is_punct(j, "(") {
                depth += 1;
            } else if self.is_punct(j, ")") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j;
                }
            }
        }
        hi
    }

    fn span_of(&self, lo: usize, hi: usize) -> Range<usize> {
        if lo < hi && hi <= self.toks.len() {
            self.toks[lo].range.start..self.toks[hi - 1].range.end
        } else {
            let at = self
                .toks
                .get(lo)
                .map(|t| t.range.start)
                .unwrap_or(self.sql.len());
            at..at
        }
    }

    fn new_scope(&mut self, parent: Option<usize>, span: Range<usize>) -> usize {
        self.out.scopes.push(Scope {
            parent,
            span,
            keyword: String::new(),
            output_columns: Vec::new(),
            output_complete: true,
            column_aliases: Vec::new(),
        });
        self.out.scopes.len() - 1
    }

    fn push_clause(&mut self, st: &BlockState, kind: ClauseKind, span: Range<usize>) {
        if st.is_root {
            self.out.clauses.push(Clause { kind, span });
        }
    }

    /// A whole query block: `[WITH ...] main-statement`.
    fn walk_query(&mut self, lo: usize, hi: usize, scope: usize, is_root: bool) {
        let mut i = lo;
        if self.is_word(i, "WITH") {
            if is_root {
                self.out.clauses.push(Clause {
                    kind: ClauseKind::With,
                    span: self.toks[i].range.clone(),
                });
            }
            i = self.parse_ctes(i + 1, hi, scope);
        }
        let main = self.upper_word(i).unwrap_or_default();
        self.out.scopes[scope].keyword = main.clone();
        if is_root {
            self.out.is_update_or_delete = matches!(main.as_str(), "UPDATE" | "DELETE");
        }
        let mut st = BlockState {
            scope,
            is_root,
            main,
            stmt_start: i,
            clause: ClauseKind::Other,
            item_start: None,
            item_alias: None,
            set_item_start: false,
            skip_next_paren: false,
        };
        self.walk_body(i, hi, &mut st);
    }

    /// `name [(cols)] AS [NOT] [MATERIALIZED] (body), ...` after `WITH`.
    fn parse_ctes(&mut self, mut i: usize, hi: usize, scope: usize) -> usize {
        if self.is_word(i, "RECURSIVE") {
            i += 1;
        }
        while i < hi && self.is_ident(i) {
            let name = unquote_ident(self.text(i));
            let name_span = self.toks[i].range.clone();
            i += 1;
            let mut columns = Vec::new();
            if self.is_punct(i, "(") {
                let close = self.matching(i, hi);
                for j in i + 1..close {
                    if self.is_ident(j) {
                        columns.push(unquote_ident(self.text(j)));
                    }
                }
                i = close + 1;
            }
            if self.is_word(i, "AS") {
                i += 1;
            }
            if self.is_word(i, "NOT") {
                i += 1;
            }
            if self.is_word(i, "MATERIALIZED") {
                i += 1;
            }
            // Register before the body so recursive references resolve.
            let cte_ix = self.out.ctes.len();
            self.out.ctes.push(CteDef {
                name,
                name_span: name_span.clone(),
                columns,
                span: name_span.clone(),
                scope,
                body_scope: None,
            });
            if i < hi && self.is_punct(i, "(") {
                let close = self.matching(i, hi);
                let body = self.new_scope(Some(scope), self.span_of(i + 1, close));
                self.out.ctes[cte_ix].body_scope = Some(body);
                self.walk_query(i + 1, close, body, false);
                let end = self.span_of(i, (close + 1).min(hi)).end;
                self.out.ctes[cte_ix].span = name_span.start..end.max(name_span.end);
                i = close + 1;
            }
            if i < hi && self.is_punct(i, ",") {
                i += 1;
            } else {
                break;
            }
        }
        i
    }

    fn walk_body(&mut self, lo: usize, hi: usize, st: &mut BlockState) {
        let mut i = lo;
        while i < hi {
            let assignment_start = st.clause == ClauseKind::Set && st.set_item_start;
            if self.is_punct(i, "(") {
                st.set_item_start = false;
                let close = self.matching(i, hi);
                if st.skip_next_paren {
                    st.skip_next_paren = false;
                } else {
                    self.paren_group(i, close, st.scope, &st.clause);
                }
                i = close + 1;
                continue;
            }
            if self.is_punct(i, ",") {
                if st.clause == ClauseKind::Select {
                    self.finish_select_item(st, i);
                    self.start_select_item(st, i + 1, hi);
                } else if st.clause == ClauseKind::Set {
                    st.set_item_start = true;
                }
                i += 1;
                continue;
            }
            if let Some(upper) = self.upper_word(i)
                && let Some(next) = self.keyword(&upper, i, hi, st)
            {
                i = next;
                continue;
            }
            st.set_item_start = false;
            i = self.expr_token(i, hi, false, assignment_start, st);
        }
        if st.clause == ClauseKind::Select {
            self.finish_select_item(st, hi);
        }
    }

    /// Handle a keyword at block level. Returns the next token index, or
    /// `None` when the word is not a structural keyword here.
    fn keyword(&mut self, upper: &str, i: usize, hi: usize, st: &mut BlockState) -> Option<usize> {
        let leading = i == st.stmt_start;
        let tok_span = self.toks[i].range.clone();
        let prev_upper = if i > 0 { self.upper_word(i - 1) } else { None };
        let ends_select = matches!(
            upper,
            "FROM"
                | "INTO"
                | "WHERE"
                | "GROUP"
                | "HAVING"
                | "ORDER"
                | "LIMIT"
                | "OFFSET"
                | "FETCH"
                | "WINDOW"
                | "QUALIFY"
                | "FOR"
                | "UNION"
                | "INTERSECT"
                | "EXCEPT"
                | "MINUS"
                | "RETURNING"
        );
        // `a IS DISTINCT FROM b` is an operator, not a clause.
        if upper == "FROM" && prev_upper.as_deref() == Some("DISTINCT") {
            return None;
        }
        if ends_select && st.clause == ClauseKind::Select {
            if upper == "FROM" && i > st.stmt_start && self.is_punct(i - 1, ",") {
                self.out.errors.push(SyntaxError {
                    message: "Unexpected trailing comma before FROM".to_string(),
                    span: self.toks[i - 1].range.clone(),
                });
            }
            self.finish_select_item(st, i);
        }
        let next = match upper {
            // INSERT ... SELECT / INSERT ... WITH: the source query is its own
            // block, so its FROM tables do not mix with the insert target.
            "SELECT" | "WITH"
                if matches!(st.main.as_str(), "INSERT" | "REPLACE")
                    && matches!(
                        st.clause,
                        ClauseKind::Insert | ClauseKind::Into | ClauseKind::Other
                    ) =>
            {
                if st.is_root {
                    self.out.is_insert_select = true;
                    self.push_clause(st, ClauseKind::Select, tok_span);
                }
                let child = self.new_scope(Some(st.scope), self.span_of(i, hi));
                self.walk_query(i, hi, child, false);
                hi
            }
            "SELECT" => {
                st.clause = ClauseKind::Select;
                self.push_clause(st, ClauseKind::Select, tok_span);
                let mut j = i + 1;
                if self.is_word(j, "DISTINCT") {
                    j += 1;
                    if self.is_word(j, "ON") && self.is_punct(j + 1, "(") {
                        let close = self.matching(j + 1, hi);
                        self.paren_group(j + 1, close, st.scope, &ClauseKind::Select);
                        j = close + 1;
                    }
                } else if self.is_word(j, "ALL") {
                    j += 1;
                }
                if self.is_word(j, "TOP") {
                    j += 1;
                    if self.is_punct(j, "(") {
                        j = self.matching(j, hi) + 1;
                    } else {
                        j += 1;
                    }
                }
                self.start_select_item(st, j, hi);
                j
            }
            "FROM" => {
                st.clause = ClauseKind::From;
                self.push_clause(st, ClauseKind::From, tok_span);
                self.parse_table_list(i + 1, hi, st.scope, TableMode::From)
            }
            "JOIN" | "STRAIGHT_JOIN" => {
                st.clause = ClauseKind::Join;
                self.push_clause(st, ClauseKind::Join, tok_span);
                self.parse_table_list(i + 1, hi, st.scope, TableMode::From)
            }
            "WHERE" => {
                if st.is_root {
                    self.out.has_where = true;
                }
                st.clause = ClauseKind::Where;
                self.push_clause(st, ClauseKind::Where, tok_span);
                i + 1
            }
            "GROUP" | "ORDER" if self.is_word(i + 1, "BY") => {
                let kind = if upper == "GROUP" {
                    ClauseKind::GroupBy
                } else {
                    ClauseKind::OrderBy
                };
                st.clause = kind.clone();
                let span = tok_span.start..self.toks[i + 1].range.end;
                self.push_clause(st, kind, span);
                i + 2
            }
            "HAVING" => {
                st.clause = ClauseKind::Having;
                self.push_clause(st, ClauseKind::Having, tok_span);
                i + 1
            }
            "LIMIT" | "OFFSET" | "FETCH" => {
                st.clause = ClauseKind::Limit;
                self.push_clause(st, ClauseKind::Limit, tok_span);
                i + 1
            }
            "WINDOW" | "QUALIFY" | "FOR" => {
                st.clause = ClauseKind::Other;
                i + 1
            }
            "INSERT" | "REPLACE" if leading => {
                st.clause = ClauseKind::Insert;
                self.push_clause(st, ClauseKind::Insert, tok_span);
                let mut j = i + 1;
                while self.is_any_word(
                    j,
                    &[
                        "IGNORE",
                        "OR",
                        "REPLACE",
                        "ROLLBACK",
                        "ABORT",
                        "FAIL",
                        "LOW_PRIORITY",
                        "DELAYED",
                        "HIGH_PRIORITY",
                    ],
                ) {
                    j += 1;
                }
                if self.is_word(j, "INTO") {
                    j = self.parse_table_list(j + 1, hi, st.scope, TableMode::Insert);
                }
                j
            }
            "INTO" => {
                if matches!(st.main.as_str(), "INSERT" | "REPLACE" | "MERGE")
                    && st.clause != ClauseKind::Select
                {
                    st.clause = ClauseKind::Into;
                    self.parse_table_list(i + 1, hi, st.scope, TableMode::Insert)
                } else {
                    // SELECT ... INTO target
                    st.clause = ClauseKind::Other;
                    i + 1
                }
            }
            "UPDATE" => {
                if leading {
                    st.clause = ClauseKind::Update;
                    self.push_clause(st, ClauseKind::Update, tok_span);
                    let mut j = i + 1;
                    while self.is_any_word(j, &["LOW_PRIORITY", "IGNORE", "ONLY"]) {
                        j += 1;
                    }
                    self.parse_table_list(j, hi, st.scope, TableMode::From)
                } else if prev_upper.as_deref() == Some("KEY") {
                    // MySQL `ON DUPLICATE KEY UPDATE a = 1`
                    st.clause = ClauseKind::Set;
                    st.set_item_start = true;
                    i + 1
                } else {
                    // FOR UPDATE, ON UPDATE CASCADE, DO UPDATE SET ...
                    st.clause = ClauseKind::Other;
                    i + 1
                }
            }
            "DELETE" => {
                if leading {
                    st.clause = ClauseKind::Delete;
                    self.push_clause(st, ClauseKind::Delete, tok_span);
                    let mut j = i + 1;
                    while self.is_any_word(j, &["LOW_PRIORITY", "QUICK", "IGNORE"]) {
                        j += 1;
                    }
                    if self.is_word(j, "FROM") {
                        st.clause = ClauseKind::From;
                        j = self.parse_table_list(j + 1, hi, st.scope, TableMode::From);
                    }
                    j
                } else {
                    st.clause = ClauseKind::Other;
                    i + 1
                }
            }
            "SET" => {
                let assigns = !leading
                    && (matches!(st.main.as_str(), "UPDATE" | "INSERT" | "REPLACE" | "MERGE")
                        || prev_upper.as_deref() == Some("UPDATE"));
                if assigns {
                    st.clause = ClauseKind::Set;
                    st.set_item_start = true;
                    self.push_clause(st, ClauseKind::Set, tok_span);
                } else {
                    st.clause = ClauseKind::Other;
                }
                i + 1
            }
            "USING" => {
                if st.clause == ClauseKind::Join {
                    st.skip_next_paren = true;
                    i + 1
                } else if matches!(st.main.as_str(), "DELETE" | "MERGE") {
                    st.clause = ClauseKind::From;
                    self.parse_table_list(i + 1, hi, st.scope, TableMode::From)
                } else {
                    i + 1
                }
            }
            "RETURNING" => {
                st.clause = ClauseKind::Returning;
                self.push_clause(st, ClauseKind::Returning, tok_span);
                i + 1
            }
            "VALUES" => {
                st.clause = ClauseKind::Values;
                self.push_clause(st, ClauseKind::Values, tok_span);
                i + 1
            }
            "UNION" | "INTERSECT" | "EXCEPT" | "MINUS" => {
                let mut j = i + 1;
                if self.is_any_word(j, &["ALL", "DISTINCT"]) {
                    j += 1;
                }
                // Each branch is its own block, a sibling of this one.
                let parent = self.out.scopes[st.scope].parent;
                let sibling = self.new_scope(parent, self.span_of(j, hi));
                self.walk_query(j, hi, sibling, false);
                hi
            }
            _ => return None,
        };
        Some(next)
    }

    fn start_select_item(&mut self, st: &mut BlockState, start: usize, hi: usize) {
        st.item_start = Some(start);
        st.item_alias = self.select_item_alias(start, hi);
    }

    /// End of the select item starting at `start`.
    fn select_item_end(&self, start: usize, hi: usize) -> usize {
        let mut depth = 0usize;
        let mut j = start;
        while j < hi {
            if self.is_punct(j, "(") {
                depth += 1;
            } else if self.is_punct(j, ")") {
                if depth == 0 {
                    return j;
                }
                depth -= 1;
            } else if depth == 0 {
                if self.is_punct(j, ",") || self.is_punct(j, ";") {
                    return j;
                }
                if let Some(u) = self.upper_word(j)
                    && matches!(
                        u.as_str(),
                        "FROM"
                            | "INTO"
                            | "WHERE"
                            | "GROUP"
                            | "HAVING"
                            | "ORDER"
                            | "LIMIT"
                            | "OFFSET"
                            | "FETCH"
                            | "WINDOW"
                            | "QUALIFY"
                            | "FOR"
                            | "UNION"
                            | "INTERSECT"
                            | "EXCEPT"
                            | "MINUS"
                            | "RETURNING"
                    )
                    && !(u == "FROM" && j > 0 && self.is_word(j - 1, "DISTINCT"))
                {
                    return j;
                }
            }
            j += 1;
        }
        hi
    }

    /// Token index of the alias of the select item starting at `start`.
    fn select_item_alias(&self, start: usize, hi: usize) -> Option<usize> {
        let end = self.select_item_end(start, hi);
        if end < start + 2 {
            return None;
        }
        let last = end - 1;
        if !self.is_ident(last) {
            return None;
        }
        if self.is_word(last - 1, "AS") {
            return Some(last);
        }
        let prev_ends_expr = match self.toks.get(last - 1) {
            Some(t) => match t.kind {
                TokenKind::String | TokenKind::QuotedIdent => true,
                TokenKind::Punct => matches!(t.text(self.sql), ")" | "]"),
                TokenKind::Word => {
                    let u = t.text(self.sql).to_ascii_uppercase();
                    !is_reserved(&u) || matches!(u.as_str(), "END" | "NULL" | "TRUE" | "FALSE")
                }
                _ => false,
            },
            None => false,
        };
        (prev_ends_expr
            && self.is_name(last)
            && !self.glued_after(last, &[":", "@", "$", "{", "."]))
        .then_some(last)
    }

    /// Record the output column of the select item ending at `end`.
    fn finish_select_item(&mut self, st: &mut BlockState, end: usize) {
        let Some(start) = st.item_start.take() else {
            return;
        };
        let alias = st.item_alias.take();
        let end = end.min(self.toks.len());
        if start >= end {
            return;
        }
        let scope = st.scope;
        if let Some(a) = alias {
            let name = unquote_ident(self.text(a));
            self.out.scopes[scope].column_aliases.push(name.clone());
            self.out.scopes[scope].output_columns.push(name);
            return;
        }
        let n = end - start;
        let name = if n == 1 && self.is_name(start) {
            Some(unquote_ident(self.text(start)))
        } else if (n == 3 || n == 5)
            && (start..end).step_by(2).all(|j| self.is_ident(j))
            && (start + 1..end).step_by(2).all(|j| self.is_punct(j, "."))
        {
            Some(unquote_ident(self.text(end - 1)))
        } else if n >= 3
            && self.is_ident(start)
            && self.is_punct(start + 1, "(")
            && self.matching(start + 1, end) == end - 1
        {
            // PostgreSQL names `count(*)` "count".
            Some(unquote_ident(self.text(start)))
        } else {
            None
        };
        match name {
            Some(n) => self.out.scopes[scope].output_columns.push(n),
            None => self.out.scopes[scope].output_complete = false,
        }
    }

    /// A parenthesized group at `open` whose `)` is at `close` (or `close` is
    /// the end of the region when unclosed).
    fn paren_group(&mut self, open: usize, close: usize, scope: usize, clause: &ClauseKind) {
        let lo = open + 1;
        if lo >= close {
            return;
        }
        if self.is_any_word(lo, &["SELECT", "WITH"]) {
            let child = self.new_scope(Some(scope), self.span_of(lo, close));
            self.walk_query(lo, close, child, false);
        } else {
            self.walk_expr(lo, close, scope, clause);
        }
    }

    /// Tokens of an expression group: no clause keywords, only references.
    fn walk_expr(&mut self, lo: usize, hi: usize, scope: usize, clause: &ClauseKind) {
        let mut i = lo;
        let dummy = BlockState {
            scope,
            is_root: false,
            main: String::new(),
            stmt_start: lo,
            clause: clause.clone(),
            item_start: None,
            item_alias: None,
            set_item_start: false,
            skip_next_paren: false,
        };
        while i < hi {
            if self.is_punct(i, "(") {
                let close = self.matching(i, hi);
                self.paren_group(i, close, scope, clause);
                i = close + 1;
                continue;
            }
            // CAST(x AS type): the rest is a type name.
            if self.is_word(i, "AS") {
                break;
            }
            i = self.expr_token(i, hi, true, false, &dummy);
        }
    }

    /// Record a column reference starting at token `i` if there is one.
    fn expr_token(
        &mut self,
        i: usize,
        hi: usize,
        expr_mode: bool,
        assignment_start: bool,
        st: &BlockState,
    ) -> usize {
        let scope = st.scope;
        let clause = &st.clause;
        let collect = matches!(
            clause,
            ClauseKind::Select
                | ClauseKind::Where
                | ClauseKind::Having
                | ClauseKind::OrderBy
                | ClauseKind::GroupBy
                | ClauseKind::Set
                | ClauseKind::Join
                | ClauseKind::Returning
        );
        let in_select = *clause == ClauseKind::Select;
        let tok = &self.toks[i];

        if self.is_punct(i, "*") {
            let is_star = collect
                && !expr_mode
                && match clause {
                    ClauseKind::Select => st.item_start == Some(i),
                    ClauseKind::Returning => {
                        i > 0 && (self.is_word(i - 1, "RETURNING") || self.is_punct(i - 1, ","))
                    }
                    _ => false,
                };
            if is_star {
                self.out.column_refs.push(ColumnRef {
                    qualifier: None,
                    qualifier_span: None,
                    column: "*".to_string(),
                    column_span: tok.range.clone(),
                    is_star: true,
                    in_select_list: in_select,
                    span: tok.range.clone(),
                    scope,
                    clause: clause.clone(),
                    is_assignment_target: false,
                });
            }
            return i + 1;
        }
        if !self.is_name(i) {
            return i + 1;
        }
        if self.glued_after(i, &[":", "@", "$", "{", "."]) {
            return i + 1;
        }
        // Alias after AS, or the select item's bare alias.
        if (i > 0 && self.is_word(i - 1, "AS")) || (!expr_mode && st.item_alias == Some(i)) {
            return i + 1;
        }
        // Typed literal: DATE '2020-01-01', INTERVAL '1 day', E'..'.
        if self
            .toks
            .get(i + 1)
            .is_some_and(|t| t.kind == TokenKind::String)
        {
            return i + 1;
        }
        // Function call.
        if self.is_punct(i + 1, "(") {
            return i + 1;
        }
        // extract(year FROM d): the field is not a column.
        if expr_mode
            && self.is_word(i + 1, "FROM")
            && i >= 2
            && self.is_punct(i - 1, "(")
            && self.is_word(i - 2, "EXTRACT")
        {
            return i + 1;
        }

        // Dotted name: a.b, s.t.c, a.*
        let mut parts = vec![i];
        let mut j = i + 1;
        let mut star_at = None;
        while j < hi && self.is_punct(j, ".") && parts.len() < 4 {
            if self.is_ident(j + 1) {
                parts.push(j + 1);
                j += 2;
            } else if self.is_punct(j + 1, "*") {
                star_at = Some(j + 1);
                j += 2;
                break;
            } else {
                break;
            }
        }
        let next = j;
        // Schema-qualified function call: pg_catalog.now()
        if star_at.is_none() && parts.len() > 1 && self.is_punct(next, "(") {
            return next;
        }
        if !collect {
            return next;
        }
        let last = *parts.last().unwrap_or(&i);
        if let Some(star) = star_at {
            let star_item = !expr_mode
                && match clause {
                    ClauseKind::Select => st.item_start == Some(i),
                    ClauseKind::Returning => true,
                    _ => false,
                };
            if star_item {
                let q = &self.toks[last];
                self.out.column_refs.push(ColumnRef {
                    qualifier: Some(unquote_ident(q.text(self.sql))),
                    qualifier_span: Some(q.range.clone()),
                    column: "*".to_string(),
                    column_span: self.toks[star].range.clone(),
                    is_star: true,
                    in_select_list: in_select,
                    span: self.toks[i].range.start..self.toks[star].range.end,
                    scope,
                    clause: clause.clone(),
                    is_assignment_target: false,
                });
            }
            return next;
        }
        let col_tok = &self.toks[last];
        let (qualifier, qualifier_span) = if parts.len() >= 2 {
            let q = &self.toks[parts[parts.len() - 2]];
            (Some(unquote_ident(q.text(self.sql))), Some(q.range.clone()))
        } else {
            (None, None)
        };
        // `x = ...` right after SET or a comma in a SET clause.
        let is_assignment_target =
            assignment_start && self.is_punct(next, "=") && !self.is_punct(next + 1, "=");
        self.out.column_refs.push(ColumnRef {
            qualifier,
            qualifier_span,
            column: unquote_ident(col_tok.text(self.sql)),
            column_span: col_tok.range.clone(),
            is_star: false,
            in_select_list: in_select,
            span: self.toks[i].range.start..col_tok.range.end,
            scope,
            clause: clause.clone(),
            is_assignment_target,
        });
        next
    }

    /// `item [, item ...]` where item is a table, subquery or table function,
    /// each with an optional alias. Returns the index after the list.
    fn parse_table_list(
        &mut self,
        mut i: usize,
        hi: usize,
        scope: usize,
        mode: TableMode,
    ) -> usize {
        loop {
            while self.is_any_word(i, &["LATERAL", "ONLY"]) {
                i += 1;
            }
            if i >= hi {
                break;
            }
            let start = self.toks[i].range.start;
            let mut schema = None;
            let mut schema_span = None;
            let table;
            let mut table_span;
            let kind;
            if self.is_punct(i, "(") {
                let close = self.matching(i, hi);
                let lo = i + 1;
                if self.is_any_word(lo, &["SELECT", "WITH", "VALUES"]) {
                    let child = self.new_scope(Some(scope), self.span_of(lo, close));
                    self.walk_query(lo, close, child, false);
                    if self.is_word(lo, "VALUES") {
                        self.out.scopes[child].output_complete = false;
                    }
                    kind = TableRefKind::Derived(child);
                    table = String::new();
                    table_span = self.span_of(i, (close + 1).min(hi));
                    i = close + 1;
                } else {
                    // Parenthesized join: FROM (a JOIN b ON ...)
                    let j = self.parse_table_list(lo, close, scope, TableMode::From);
                    let mut st = BlockState {
                        scope,
                        is_root: false,
                        main: String::new(),
                        stmt_start: lo,
                        clause: ClauseKind::From,
                        item_start: None,
                        item_alias: None,
                        set_item_start: false,
                        skip_next_paren: false,
                    };
                    self.walk_body(j, close, &mut st);
                    i = close + 1;
                    if i < hi && self.is_punct(i, ",") {
                        i += 1;
                        continue;
                    }
                    break;
                }
            } else if self.is_name(i) {
                let mut parts = vec![i];
                let mut j = i + 1;
                while parts.len() < 3 && self.is_punct(j, ".") && self.is_ident(j + 1) {
                    parts.push(j + 1);
                    j += 2;
                }
                let last = parts[parts.len() - 1];
                table = unquote_ident(self.text(last));
                table_span = self.toks[last].range.clone();
                if parts.len() >= 2 {
                    let s = parts[parts.len() - 2];
                    schema = Some(unquote_ident(self.text(s)));
                    schema_span = Some(self.toks[s].range.clone());
                }
                i = j;
                if mode != TableMode::Insert && self.is_punct(i, "(") {
                    let close = self.matching(i, hi);
                    self.walk_expr(i + 1, close, scope, &ClauseKind::From);
                    i = close + 1;
                    kind = TableRefKind::Function;
                } else if schema.is_none() && self.out.visible_cte(scope, &table).is_some() {
                    kind = TableRefKind::Cte;
                } else {
                    kind = TableRefKind::Table;
                }
            } else {
                break;
            }

            let mut alias = None;
            let mut alias_span = None;
            if self.is_word(i, "AS") {
                i += 1;
                if self.is_ident(i) {
                    alias = Some(i);
                    i += 1;
                }
            } else if mode != TableMode::Insert && self.is_name(i) {
                alias = Some(i);
                i += 1;
            }
            let mut end = self.toks[(i.min(hi).max(1)) - 1].range.end;
            let mut alias_text = None;
            if let Some(a) = alias {
                let name = unquote_ident(self.text(a));
                alias_span = Some(self.toks[a].range.clone());
                alias_text = Some(name);
                // Column aliases: AS t(a, b)
                if mode != TableMode::Insert && self.is_punct(i, "(") {
                    let close = self.matching(i, hi);
                    let cols: Vec<String> = (i + 1..close)
                        .filter(|&j| self.is_ident(j))
                        .map(|j| unquote_ident(self.text(j)))
                        .collect();
                    if let TableRefKind::Derived(child) = kind {
                        self.out.scopes[child].output_columns = cols;
                        self.out.scopes[child].output_complete = true;
                    }
                    i = close + 1;
                }
                end = self.toks[(i.min(hi).max(1)) - 1].range.end;
            }
            // MySQL index hints: USE INDEX (...)
            while self.is_any_word(i, &["USE", "FORCE", "IGNORE"])
                && self.is_any_word(i + 1, &["INDEX", "KEY"])
            {
                i += 2;
                if self.is_word(i, "FOR") {
                    i += 1;
                    while self.is_any_word(i, &["JOIN", "ORDER", "GROUP", "BY"]) {
                        i += 1;
                    }
                }
                if self.is_punct(i, "(") {
                    i = self.matching(i, hi) + 1;
                }
            }

            let (table, table_span_final) = match (kind, &alias_text) {
                // Derived tables are known by their alias.
                (TableRefKind::Derived(_), Some(a)) => {
                    table_span = alias_span.clone().unwrap_or(table_span);
                    (a.clone(), table_span)
                }
                _ => (table, table_span),
            };
            self.out.table_refs.push(TableRef {
                schema,
                schema_span,
                table,
                table_span: table_span_final,
                alias: alias_text,
                alias_span,
                is_cte: matches!(kind, TableRefKind::Cte | TableRefKind::Derived(_)),
                span: start..end.max(start),
                scope,
                kind,
            });

            if mode != TableMode::Insert && i < hi && self.is_punct(i, ",") {
                i += 1;
                continue;
            }
            break;
        }
        i
    }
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
                // `a::type` cast: skip both colons.
                if i + 1 < tokens.len()
                    && tokens[i + 1].range.start == tok.range.end
                    && tokens[i + 1].text(sql) == ":"
                {
                    i += 2;
                    continue;
                }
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

fn is_number_token(tok: &Token, sql: &str) -> bool {
    tok.kind == TokenKind::Word && tok.text(sql).starts_with(|c: char| c.is_ascii_digit())
}

/// Strip identifier quotes and undo doubled-quote escapes. Unterminated or
/// lone quotes (`"`, `` ` ``) are handled without panicking.
fn unquote_ident(s: &str) -> String {
    let close = match s.as_bytes().first() {
        Some(b'"') => '"',
        Some(b'`') => '`',
        Some(b'[') => ']',
        _ => return s.to_string(),
    };
    let inner = &s[1..];
    let inner = inner.strip_suffix(close).unwrap_or(inner);
    if close == ']' {
        inner.to_string()
    } else {
        let q = close.to_string();
        inner.replace(&format!("{q}{q}"), &q)
    }
}

/// Words that never name a table, alias or column when unquoted.
fn is_reserved(upper: &str) -> bool {
    is_clause_keyword(upper)
        || is_sql_keyword(upper)
        || matches!(
            upper,
            "NATURAL"
                | "OUTER"
                | "LATERAL"
                | "WINDOW"
                | "FOR"
                | "FETCH"
                | "QUALIFY"
                | "TABLESAMPLE"
                | "USE"
                | "FORCE"
                | "IGNORE"
                | "STRAIGHT_JOIN"
                | "INTO"
                | "WITH"
                | "DO"
                | "CONFLICT"
                | "INSERT"
                | "UPDATE"
                | "DELETE"
                | "MINUS"
        )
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
            | "NULLS"
            | "FIRST"
            | "LAST"
            | "OVER"
            | "PARTITION"
            | "ROWS"
            | "RANGE"
            | "GROUPS"
            | "PRECEDING"
            | "FOLLOWING"
            | "UNBOUNDED"
            | "CURRENT"
            | "ROW"
            | "FILTER"
            | "WITHIN"
            | "INTERVAL"
            | "ESCAPE"
            | "SIMILAR"
            | "ANY"
            | "SOME"
            | "ARRAY"
            | "COLLATE"
            | "DEFAULT"
            | "RECURSIVE"
            | "MATERIALIZED"
            | "DUPLICATE"
            | "KEY"
            | "NOTHING"
            | "SHARE"
            | "NOWAIT"
            | "SKIP"
            | "LOCKED"
            | "OF"
            | "NEXT"
            | "ONLY"
            | "TOP"
            | "ISNULL"
            | "NOTNULL"
            | "REGEXP"
            | "RLIKE"
            | "DIV"
            | "MOD"
            | "XOR"
            | "UNKNOWN"
            | "AT"
            | "TIME"
            | "ZONE"
            | "BOTH"
            | "LEADING"
            | "TRAILING"
            | "SYMMETRIC"
            | "CURRENT_DATE"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "SESSION_USER"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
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
        // The CTE body has its own scope; the main query sees `active` and `users`.
        let top: Vec<&TableRef> = parsed.tables_in_scope(0).collect();
        assert_eq!(top.len(), 2);
        assert!(top[0].is_cte);
        assert_eq!(top[0].kind, TableRefKind::Cte);
        assert!(!top[1].is_cte);
        let body = parsed.ctes[0].body_scope.unwrap();
        assert_eq!(parsed.tables_in_scope(body).next().unwrap().table, "users");
        assert_eq!(parsed.scopes[body].output_columns, vec!["id"]);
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

    fn table_names(sql: &str) -> Vec<String> {
        parse_statement(sql, Dialect::Postgres)
            .table_refs
            .iter()
            .map(|t| t.table.clone())
            .collect()
    }

    fn column_names(sql: &str) -> Vec<String> {
        parse_statement(sql, Dialect::Postgres)
            .column_refs
            .iter()
            .map(|c| c.column.clone())
            .collect()
    }

    #[test]
    fn lone_quotes_do_not_panic() {
        for sql in [
            "SELECT \"",
            "SELECT `",
            "SELECT * FROM \"",
            "WITH \"",
            "SELECT a.\"",
            "UPDATE \"",
            "\"",
            "`",
            "[",
        ] {
            for d in [
                Dialect::Generic,
                Dialect::Postgres,
                Dialect::MySql,
                Dialect::Sqlite,
            ] {
                let _ = parse_statement(sql, d);
            }
        }
        assert_eq!(unquote_ident("\""), "");
        assert_eq!(unquote_ident("`"), "");
        assert_eq!(unquote_ident("\"a\"\"b\""), "a\"b");
        assert_eq!(unquote_ident("\"abc"), "abc");
    }

    #[test]
    fn no_false_trailing_comma_error() {
        for sql in [
            "SELECT * FROM t",
            "SELECT count(*) FROM t",
            "SELECT (a) FROM t",
        ] {
            assert!(
                parse_statement(sql, Dialect::Postgres).errors.is_empty(),
                "{sql}"
            );
        }
        let errs = parse_statement("SELECT a, FROM t", Dialect::Postgres).errors;
        assert_eq!(errs.len(), 1);
        assert!(errs[0].message.contains("trailing comma"));
    }

    #[test]
    fn double_colon_cast_is_not_a_param() {
        let params = extract_params("SELECT a::text FROM t WHERE id = :id", Dialect::Postgres);
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "id");
        let (sql, names) = rewrite_params_for_dialect("SELECT a::text, :id", Dialect::Postgres);
        assert_eq!(sql, "SELECT a::text, $1");
        assert_eq!(names, vec!["id"]);
    }

    #[test]
    fn numbers_are_not_columns() {
        assert_eq!(
            column_names("SELECT a, 2.5 FROM t WHERE id = 1 OR b > 1e5 LIMIT 10"),
            vec!["a", "id", "b"]
        );
    }

    #[test]
    fn table_refs_around_subqueries_and_keywords() {
        assert_eq!(
            table_names(
                "SELECT * FROM users WHERE id IN (SELECT user_id FROM orders) AND name = 'x'"
            ),
            vec!["users", "orders"]
        );
        assert_eq!(
            table_names("SELECT (SELECT max(id) FROM orders) AS m FROM users"),
            vec!["orders", "users"]
        );
        assert_eq!(
            table_names("UPDATE users SET name = (SELECT max(id) FROM orders WHERE orders.id = 1)"),
            vec!["users", "orders"]
        );
        assert_eq!(
            table_names("SELECT * FROM a, b AS x, c y WHERE 1 = 1"),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn only_top_level_update_delete_are_flagged() {
        let p = |sql: &str, d: Dialect| parse_statement(sql, d).is_update_or_delete;
        assert!(!p("SELECT * FROM users FOR UPDATE", Dialect::Postgres));
        assert!(!p(
            "INSERT INTO users (id) VALUES (1) ON DUPLICATE KEY UPDATE id = 2",
            Dialect::MySql
        ));
        assert!(!p(
            "CREATE TABLE z (b int REFERENCES users ON DELETE CASCADE ON UPDATE CASCADE)",
            Dialect::Postgres
        ));
        assert!(!p(
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
            Dialect::Postgres
        ));
        assert!(p("DELETE FROM t", Dialect::Postgres));
        assert!(p(
            "WITH x AS (SELECT 1) UPDATE t SET a = 1",
            Dialect::Postgres
        ));
    }

    #[test]
    fn has_where_is_top_level_only() {
        let w = |sql: &str| parse_statement(sql, Dialect::Postgres).has_where;
        assert!(!w("DELETE FROM t USING (SELECT id FROM u WHERE x = 1) s"));
        assert!(!w("UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = 1)"));
        assert!(w("DELETE FROM t WHERE id IN (SELECT 1)"));
        assert!(w("WITH c AS (SELECT 1) DELETE FROM t WHERE id = 1"));
    }

    #[test]
    fn cte_column_list() {
        let p = parse_statement(
            "WITH a (x, y) AS (SELECT 1, 2) SELECT * FROM a",
            Dialect::Postgres,
        );
        assert_eq!(p.ctes.len(), 1);
        assert_eq!(p.ctes[0].columns, vec!["x", "y"]);
        assert_eq!(p.table_refs.len(), 1);
        assert!(p.table_refs[0].is_cte);
    }

    #[test]
    fn column_aliases_are_not_column_refs() {
        assert_eq!(
            column_names("SELECT x AS total, count(*) n, y z FROM t ORDER BY total"),
            vec!["x", "y", "total"]
        );
    }

    #[test]
    fn subqueries_get_their_own_scope() {
        let sql = "SELECT s.n FROM (SELECT count(*) AS n FROM orders o) AS s JOIN users u ON u.id = s.n \
                   WHERE u.id IN (SELECT user_id FROM orders)";
        let p = parse_statement(sql, Dialect::Postgres);
        let top: Vec<&TableRef> = p.tables_in_scope(0).collect();
        assert_eq!(top.len(), 2, "{top:?}");
        assert_eq!(top[0].table, "s");
        assert_eq!(top[0].alias.as_deref(), Some("s"));
        let TableRefKind::Derived(child) = top[0].kind else {
            panic!("derived table expected: {:?}", top[0]);
        };
        assert_eq!(p.scopes[child].output_columns, vec!["n"]);
        assert_eq!(p.source_columns(top[0]), Some(vec!["n".to_string()]));
        let inner: Vec<&str> = p.tables_in_scope(child).map(|t| t.exposed_name()).collect();
        assert_eq!(inner, vec!["o"]);
        assert_eq!(top[1].exposed_name(), "u");
        // The WHERE subquery's table lives in a child scope of the statement.
        let orders: Vec<&TableRef> = p
            .table_refs
            .iter()
            .filter(|t| t.table == "orders")
            .collect();
        assert_eq!(orders.len(), 2);
        assert!(orders.iter().all(|t| t.scope != 0));
        // A correlated reference resolves to the outer table.
        let p = parse_statement(
            "SELECT 1 FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
            Dialect::Postgres,
        );
        let uid = p.column_refs.iter().find(|c| c.column == "id").unwrap();
        assert_ne!(uid.scope, 0);
        assert_eq!(p.resolve_qualifier(uid.scope, "u").unwrap().table, "users");
    }

    /// No public tabula-sql entry point may panic, whatever the input.
    #[test]
    fn never_panics_on_truncated_or_odd_input() {
        use crate::{
            Catalog, ColumnMeta, SchemaMeta, TableMeta, analyze, expand_star, inspect,
            qualify_columns, rename_alias_or_cte, resolve_target_at, validate_generated_sql,
        };
        let col = |n: &str| ColumnMeta {
            name: n.into(),
            type_name: "int".into(),
            nullable: true,
            primary_key: false,
        };
        let cat = Catalog {
            default_schema: Some("public".into()),
            schemas: vec![SchemaMeta {
                name: "public".into(),
                tables: Some(vec![
                    TableMeta {
                        name: "users".into(),
                        view: false,
                        columns: vec![col("id"), col("name"), col("User Name")],
                    },
                    TableMeta {
                        name: "t".into(),
                        view: false,
                        columns: vec![col("a"), col("b")],
                    },
                ]),
            }],
        };
        let samples = [
            "WITH a(x, y) AS (SELECT 1, 2), b AS MATERIALIZED (SELECT * FROM a) SELECT \"q\"\"x\".* , `b`.c, [d] FROM a JOIN b ON a.x = b.c WHERE x IN (SELECT 1 FROM t) AND y::int = $1 AND z = :name AND w = ${v} ORDER BY 1;",
            "INSERT INTO s.t (a, \"b\") SELECT * FROM (SELECT $$body ' \" $$ AS q) x RETURNING *; UPDATE t SET a = 1 -- c\n WHERE b = E'\\'' ; DELETE FROM t /* x */",
            "SELECT `a`, \"b\", 'c' # comment\n FROM t WHERE a <=> b LIMIT 1, 2",
            "select é.ü, 'ß' from \"日本\" é where é.ü = 'ü'",
            "SELECT u.\"User Name\", (SELECT max(o.id) FROM t o WHERE o.a = u.id) m FROM users u LEFT JOIN LATERAL generate_series(1, 2) g(n) ON true WHERE u.name != NULL GROUP BY 1 HAVING count(*) > 1 UNION ALL SELECT * FROM (VALUES (1, 2)) v(a, b) FOR UPDATE",
            "UPDATE users u SET name = NULL, id = DEFAULT FROM t WHERE t.a = u.id RETURNING u.*; INSERT INTO t VALUES (1) ON CONFLICT (a) DO UPDATE SET b = EXCLUDED.b; DELETE FROM t USING users WHERE t.a = users.id",
        ];
        let odd = [
            "",
            " ",
            ";",
            ";;",
            "\"",
            "`",
            "[",
            "]",
            "'",
            "(",
            ")",
            "((",
            "))",
            ".",
            "*",
            ",",
            ":",
            "::",
            "$",
            "${",
            "?",
            "SELECT",
            "SELECT \"",
            "SELECT `",
            "SELECT * FROM \"",
            "WITH \"",
            "SELECT a.\"",
            "UPDATE \"",
            "WITH",
            "WITH a",
            "WITH a(",
            "WITH a AS (",
            "SELECT (",
            "SELECT )",
            "FROM",
            "FROM (",
            "JOIN",
            "UPDATE",
            "DELETE",
            "INSERT INTO",
            "SET",
            "SELECT * FROM t AS",
            "SELECT a. FROM t",
            "SELECT .a",
            "x.y.z.w.v",
            "é",
            "日本語",
            "SELECT 'é",
            "SELECT \"é",
            "\u{0}",
            "SELECT * FROM t t t t",
            "UNION",
            "SELECT 1 UNION",
            "SELECT * FROM (",
            "SELECT * FROM ()",
            "SELECT * FROM (SELECT",
            "a = NULL",
            "!= NULL",
            "SET = NULL",
            "ON DUPLICATE KEY UPDATE",
            "EXPLAIN",
            "EXPLAIN ANALYZE",
            "SELECT INTO",
        ];
        let dialects = [
            Dialect::Generic,
            Dialect::Postgres,
            Dialect::MySql,
            Dialect::Sqlite,
        ];
        let mut inputs: Vec<String> = odd.iter().map(|s| s.to_string()).collect();
        for s in samples {
            // Every prefix, and every fourth suffix.
            for (n, (i, _)) in s.char_indices().chain([(s.len(), ' ')]).enumerate() {
                inputs.push(s[..i].to_string());
                if n % 4 == 1 {
                    inputs.push(s[i..].to_string());
                }
            }
        }
        for sql in &inputs {
            for d in dialects {
                let result = std::panic::catch_unwind(|| {
                    let _ = parse_statement(sql, d);
                    let _ = extract_params(sql, d);
                    let _ = rewrite_params_for_dialect(sql, d);
                    let _ = analyze(sql, d);
                    let _ = inspect(sql, d, Some(&cat), None);
                    let _ = validate_generated_sql(sql, d);
                    let _ = qualify_columns(sql, d, &cat, Some("public"));
                    let offsets: Vec<usize> = if sql.len() <= 24 {
                        (0..=sql.len() + 1).collect()
                    } else {
                        vec![sql.len() / 3, sql.len() / 2, sql.len()]
                    };
                    for off in offsets {
                        let _ = rename_alias_or_cte(sql, off, "n", d);
                        let _ = expand_star(sql, off, d, &cat, None);
                        let _ = resolve_target_at(sql, off, d);
                    }
                });
                assert!(result.is_ok(), "panicked on {sql:?} ({d:?})");
            }
        }
    }

    #[test]
    fn set_targets_are_marked() {
        let p = parse_statement("UPDATE t SET a = b, c = 1 WHERE d = 2", Dialect::Postgres);
        let targets: Vec<&str> = p
            .column_refs
            .iter()
            .filter(|c| c.is_assignment_target)
            .map(|c| c.column.as_str())
            .collect();
        assert_eq!(targets, vec!["a", "c"]);
        let all: Vec<&str> = p.column_refs.iter().map(|c| c.column.as_str()).collect();
        assert_eq!(all, vec!["a", "b", "c", "d"]);
    }
}
