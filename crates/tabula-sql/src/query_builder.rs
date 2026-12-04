//! Visual Query Builder model (`QueryModel`) with bidirectional SQL sync.

use crate::{Dialect, Lexer, TokenKind, quote_if_needed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub fn as_sql(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
        }
    }

    /// The same join seen from the other side (`a LEFT JOIN b` = `b RIGHT JOIN a`).
    fn flipped(self) -> Self {
        match self {
            JoinKind::Left => JoinKind::Right,
            JoinKind::Right => JoinKind::Left,
            k => k,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbTable {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

impl QbTable {
    pub fn qualifier(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

/// `left_table.left_column = right_table.right_column`; `kind` reads as
/// `left_table <kind> JOIN right_table`. Tables are named by qualifier
/// (alias, or table name when there is none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbJoin {
    pub kind: JoinKind,
    pub left_table: String,
    pub left_column: String,
    pub right_table: String,
    pub right_column: String,
}

/// A join whose `ON` condition is not a plain column equality, kept as SQL
/// text: `<kind> JOIN <table> ON <on>`. `table` is the joined table's
/// qualifier (alias, or table name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbRawJoin {
    pub kind: JoinKind,
    pub table: String,
    pub on: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggregateFn {
    pub fn as_sql(self) -> &'static str {
        match self {
            AggregateFn::Count => "COUNT",
            AggregateFn::Sum => "SUM",
            AggregateFn::Avg => "AVG",
            AggregateFn::Min => "MIN",
            AggregateFn::Max => "MAX",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [
            AggregateFn::Count,
            AggregateFn::Sum,
            AggregateFn::Avg,
            AggregateFn::Min,
            AggregateFn::Max,
        ]
        .into_iter()
        .find(|a| a.as_sql().eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbColumn {
    pub table: Option<String>,
    pub column: String,
    pub alias: Option<String>,
    pub aggregate: Option<AggregateFn>,
    pub group_by: bool,
    pub sort: Option<SortDir>,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionNode {
    Predicate {
        left: String,
        op: String,
        right: String,
    },
    Group {
        op: LogicalOp,
        children: Vec<ConditionNode>,
    },
    /// A condition the builder cannot break down, kept as SQL text.
    Raw(String),
}

impl ConditionNode {
    pub fn to_sql(&self) -> String {
        match self {
            ConditionNode::Predicate { left, op, right } => {
                if right.is_empty() {
                    format!("{left} {op}")
                } else {
                    format!("{left} {op} {right}")
                }
            }
            ConditionNode::Raw(sql) => sql.trim().to_string(),
            ConditionNode::Group { op, children } => {
                let sep = match op {
                    LogicalOp::And => " AND ",
                    LogicalOp::Or => " OR ",
                };
                let parts: Vec<String> = children
                    .iter()
                    .filter_map(|c| {
                        let s = c.to_sql();
                        if s.is_empty() {
                            // Empty groups (and empty raw text) are left out.
                            None
                        } else if matches!(c, ConditionNode::Group { .. })
                            || has_top_level_logic(&s)
                        {
                            Some(format!("({s})"))
                        } else {
                            Some(s)
                        }
                    })
                    .collect();
                parts.join(sep)
            }
        }
    }
}

/// Whether `sql` has an `AND`/`OR` outside parentheses (so it needs
/// parentheses inside a group).
fn has_top_level_logic(sql: &str) -> bool {
    let mut depth = 0i32;
    Lexer::new(sql, Dialect::Generic).any(|t| {
        match (t.kind, t.text(sql)) {
            (TokenKind::Punct, "(") => depth += 1,
            (TokenKind::Punct, ")") => depth -= 1,
            _ => {}
        }
        depth == 0 && (t.is_word(sql, "AND") || t.is_word(sql, "OR"))
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryModel {
    pub distinct: bool,
    pub tables: Vec<QbTable>,
    pub joins: Vec<QbJoin>,
    /// Joins with a free-form `ON` condition (see [`QbRawJoin`]).
    pub raw_joins: Vec<QbRawJoin>,
    pub columns: Vec<QbColumn>,
    pub where_clause: Option<ConditionNode>,
    pub having_clause: Option<ConditionNode>,
    pub limit: Option<usize>,
}

fn column_ref(c: &QbColumn, dialect: Dialect) -> String {
    let column = if c.column == "*" {
        "*".to_string()
    } else {
        quote_if_needed(&c.column, dialect)
    };
    match &c.table {
        Some(t) => format!("{}.{column}", quote_if_needed(t, dialect)),
        None => column,
    }
}

fn column_expr(c: &QbColumn, dialect: Dialect) -> String {
    let base = column_ref(c, dialect);
    match c.aggregate {
        Some(agg) => format!("{}({base})", agg.as_sql()),
        None => base,
    }
}

fn find_table(tables: &[QbTable], name: &str) -> Option<usize> {
    tables
        .iter()
        .position(|t| t.qualifier().eq_ignore_ascii_case(name))
        .or_else(|| {
            tables
                .iter()
                .position(|t| t.name.eq_ignore_ascii_case(name))
        })
}

impl QueryModel {
    pub fn to_sql(&self, dialect: Dialect) -> String {
        self.to_sql_with_warnings(dialect).0
    }

    /// Like [`to_sql`](Self::to_sql), plus warnings for parts of the model
    /// that could not be expressed (e.g. a join naming a table that is not in
    /// the query). Nothing is left out silently.
    pub fn to_sql_with_warnings(&self, dialect: Dialect) -> (String, Vec<String>) {
        let mut warnings = Vec::new();
        let mut out = String::new();
        out.push_str("SELECT ");
        if self.distinct {
            out.push_str("DISTINCT ");
        }

        let visible_cols: Vec<String> = self
            .columns
            .iter()
            .filter(|c| c.visible)
            .map(|c| {
                let expr = column_expr(c, dialect);
                match &c.alias {
                    Some(alias) => format!("{expr} AS {}", quote_if_needed(alias, dialect)),
                    None => expr,
                }
            })
            .collect();

        if visible_cols.is_empty() {
            out.push('*');
        } else {
            out.push_str(&visible_cols.join(", "));
        }

        self.push_from(&mut out, &mut warnings, dialect);

        if let Some(w) = &self.where_clause {
            let s = w.to_sql();
            if !s.is_empty() {
                out.push_str("\nWHERE ");
                out.push_str(&s);
            }
        }

        let mut group_cols = Vec::new();
        for c in self.columns.iter().filter(|c| c.group_by) {
            if c.aggregate.is_some() {
                warnings.push(format!(
                    "cannot group by the aggregate {}",
                    column_expr(c, dialect)
                ));
            } else {
                group_cols.push(column_ref(c, dialect));
            }
        }
        if !group_cols.is_empty() {
            out.push_str("\nGROUP BY ");
            out.push_str(&group_cols.join(", "));
        }

        if let Some(h) = &self.having_clause {
            let s = h.to_sql();
            if !s.is_empty() {
                out.push_str("\nHAVING ");
                out.push_str(&s);
            }
        }

        let order_cols: Vec<String> = self
            .columns
            .iter()
            .filter_map(|c| {
                let dir = c.sort?;
                // An aggregate sorts by its value: by its output name when it
                // has one, otherwise by the aggregate expression.
                let key = match (&c.alias, c.aggregate) {
                    (Some(alias), Some(_)) if c.visible => quote_if_needed(alias, dialect),
                    _ => column_expr(c, dialect),
                };
                Some(match dir {
                    SortDir::Asc => format!("{key} ASC"),
                    SortDir::Desc => format!("{key} DESC"),
                })
            })
            .collect();
        if !order_cols.is_empty() {
            out.push_str("\nORDER BY ");
            out.push_str(&order_cols.join(", "));
        }

        if let Some(lim) = self.limit {
            out.push_str(&format!("\nLIMIT {lim}"));
        }

        (out, warnings)
    }

    /// `FROM` with every table and join. Tables are emitted in model order,
    /// except that a table is brought forward once something already emitted
    /// joins to it; tables nothing joins to become `CROSS JOIN`s.
    fn push_from(&self, out: &mut String, warnings: &mut Vec<String>, dialect: Dialect) {
        let n = self.tables.len();
        let describe = |j: &QbJoin| {
            format!(
                "{}.{} = {}.{}",
                j.left_table, j.left_column, j.right_table, j.right_column
            )
        };
        // Resolve join endpoints to table indexes.
        let mut joins: Vec<(usize, usize, &QbJoin)> = Vec::new();
        for j in &self.joins {
            match (
                find_table(&self.tables, &j.left_table),
                find_table(&self.tables, &j.right_table),
            ) {
                (Some(l), Some(r)) => joins.push((l, r, j)),
                _ => warnings.push(format!(
                    "join {} names a table that is not in the query; it was left out",
                    describe(j)
                )),
            }
        }
        let mut raw: Vec<(usize, &QbRawJoin)> = Vec::new();
        for j in &self.raw_joins {
            match find_table(&self.tables, &j.table) {
                Some(t) => raw.push((t, j)),
                None => warnings.push(format!(
                    "join to {} names a table that is not in the query; it was left out",
                    j.table
                )),
            }
        }

        let Some(first) = self.tables.first() else {
            if !joins.is_empty() || !raw.is_empty() {
                warnings.push("joins without tables were left out".to_string());
            }
            return;
        };
        out.push_str("\nFROM ");
        out.push_str(&format_table_ref(first, dialect));

        let mut emitted = vec![false; n];
        emitted[0] = true;
        let mut used = vec![false; joins.len()];
        let connects = |t: usize, emitted: &[bool], used: &[bool]| {
            joins.iter().enumerate().any(|(k, &(l, r, _))| {
                !used[k] && ((l == t && emitted[r]) || (r == t && emitted[l]))
            }) || raw.iter().any(|&(rt, _)| rt == t)
        };
        while let Some(t) = (0..n)
            .find(|&t| !emitted[t] && connects(t, &emitted, &used))
            .or_else(|| (0..n).find(|&t| !emitted[t]))
        {
            emitted[t] = true;
            let mut kind = None;
            let mut conditions = Vec::new();
            for (k, &(l, r, j)) in joins.iter().enumerate() {
                if used[k] || !((l == t && emitted[r]) || (r == t && emitted[l])) {
                    continue;
                }
                used[k] = true;
                // Seen from the already emitted side, `t` is on the right.
                let k_here = if r == t { j.kind } else { j.kind.flipped() };
                match kind {
                    None => kind = Some(k_here),
                    Some(existing) if existing != k_here => warnings.push(format!(
                        "conflicting join kinds for {}; using {}",
                        self.tables[t].qualifier(),
                        existing.as_sql()
                    )),
                    _ => {}
                }
                conditions.push(format!(
                    "{}.{} = {}.{}",
                    quote_if_needed(&j.left_table, dialect),
                    quote_if_needed(&j.left_column, dialect),
                    quote_if_needed(&j.right_table, dialect),
                    quote_if_needed(&j.right_column, dialect),
                ));
            }
            for &(_, j) in raw.iter().filter(|&&(rt, _)| rt == t) {
                kind.get_or_insert(j.kind);
                conditions.push(j.on.trim().to_string());
            }
            let table = format_table_ref(&self.tables[t], dialect);
            match kind {
                Some(kind) => {
                    if kind == JoinKind::Full && dialect == Dialect::MySql {
                        warnings.push(format!(
                            "MySQL has no FULL JOIN; the join to {} will not run there",
                            self.tables[t].qualifier()
                        ));
                    }
                    let on = if conditions.len() > 1 {
                        conditions
                            .iter()
                            .map(|c| {
                                if has_top_level_logic(c) {
                                    format!("({c})")
                                } else {
                                    c.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" AND ")
                    } else {
                        conditions.concat()
                    };
                    out.push_str(&format!("\n{} {table} ON {on}", kind.as_sql()));
                }
                None => out.push_str(&format!("\nCROSS JOIN {table}")),
            }
        }
        for (k, &(_, _, j)) in joins.iter().enumerate() {
            if !used[k] {
                warnings.push(format!(
                    "join {} could not be placed; it was left out",
                    describe(j)
                ));
            }
        }
    }

    /// Reconstruct a `QueryModel` from a single, simple `SELECT`: tables
    /// (with aliases) and joins, selected columns (with aggregates and
    /// aliases), `WHERE`/`HAVING` (flat AND/OR of comparisons, anything else
    /// as raw conditions), `GROUP BY`, `ORDER BY` and `LIMIT`. Parts the
    /// builder cannot represent are reported as human-readable warnings.
    pub fn from_sql(sql: &str, dialect: Dialect) -> (Self, Vec<String>) {
        SqlReader::new(sql, dialect).read()
    }
}

fn format_table_ref(t: &QbTable, dialect: Dialect) -> String {
    let base = if let Some(s) = &t.schema {
        format!(
            "{}.{}",
            quote_if_needed(s, dialect),
            quote_if_needed(&t.name, dialect)
        )
    } else {
        quote_if_needed(&t.name, dialect)
    };
    if let Some(a) = &t.alias {
        format!("{base} {}", quote_if_needed(a, dialect))
    } else {
        base
    }
}

// ---------------------------------------------------------------------------
// SQL -> model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Tk<'a> {
    kind: TokenKind,
    text: &'a str,
    start: usize,
    end: usize,
}

impl Tk<'_> {
    fn is_word(&self, w: &str) -> bool {
        self.kind == TokenKind::Word && self.text.eq_ignore_ascii_case(w)
    }

    fn is_punct(&self, p: &str) -> bool {
        self.kind == TokenKind::Punct && self.text == p
    }

    fn is_name(&self) -> bool {
        match self.kind {
            TokenKind::Word => !self.text.starts_with(|c: char| c.is_ascii_digit()),
            TokenKind::QuotedIdent => true,
            _ => false,
        }
    }
}

/// Words that end a table reference or select item, so they are never read
/// as a bare alias.
const NOT_ALIAS: &[&str] = &[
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
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "FETCH",
    "FOR",
    "WINDOW",
    "FROM",
    "SELECT",
    "INTO",
    "LATERAL",
    "AND",
    "OR",
    "NOT",
    "IS",
    "NULL",
    "ASC",
    "DESC",
    "BY",
    "DISTINCT",
    "ALL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
];

fn text_of(sql: &str, toks: &[Tk]) -> String {
    match (toks.first(), toks.last()) {
        (Some(a), Some(b)) => sql[a.start..b.end].to_string(),
        _ => String::new(),
    }
}

/// Index of the `)` matching the `(` at `open`.
fn matching_paren(toks: &[Tk], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Split at top-level (depth 0) commas.
fn split_commas<'t, 'a>(toks: &'t [Tk<'a>]) -> Vec<&'t [Tk<'a>]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_punct(",") {
            parts.push(&toks[start..i]);
            start = i + 1;
        }
    }
    parts.push(&toks[start..]);
    parts
}

/// Split at a top-level logical keyword (`AND`/`OR`), skipping parentheses,
/// `CASE ... END` and the `AND` of `BETWEEN x AND y`.
fn split_logic<'t, 'a>(toks: &'t [Tk<'a>], kw: &str) -> Vec<&'t [Tk<'a>]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut between = false;
    let mut start = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.is_punct("(") || t.is_word("CASE") {
            depth += 1;
        } else if t.is_punct(")") || t.is_word("END") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_word("BETWEEN") {
            between = true;
        } else if depth == 0 && t.is_word(kw) {
            if kw.eq_ignore_ascii_case("AND") && between {
                between = false;
            } else {
                parts.push(&toks[start..i]);
                start = i + 1;
            }
        }
    }
    parts.push(&toks[start..]);
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clause {
    Select,
    From,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Limit,
    Other,
}

struct SqlReader<'a> {
    sql: &'a str,
    dialect: Dialect,
    toks: Vec<Tk<'a>>,
    warnings: Vec<String>,
    model: QueryModel,
}

impl<'a> SqlReader<'a> {
    fn new(sql: &'a str, dialect: Dialect) -> Self {
        let mut warnings = Vec::new();
        let mut toks = Vec::new();
        let mut comments = false;
        for t in Lexer::new(sql, dialect) {
            match t.kind {
                TokenKind::Whitespace => {}
                TokenKind::Comment => comments = true,
                kind => toks.push(Tk {
                    kind,
                    text: &sql[t.range.clone()],
                    start: t.range.start,
                    end: t.range.end,
                }),
            }
        }
        if comments {
            warnings.push("comments are not kept by the visual builder".to_string());
        }
        // Only the first statement.
        if let Some(semi) = toks.iter().position(|t| t.is_punct(";")) {
            if toks[semi + 1..].iter().any(|t| !t.is_punct(";")) {
                warnings.push("only the first statement is shown in the visual builder".into());
            }
            toks.truncate(semi);
        }
        Self {
            sql,
            dialect,
            toks,
            warnings,
            model: QueryModel::default(),
        }
    }

    fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }

    fn read(mut self) -> (QueryModel, Vec<String>) {
        let toks = std::mem::take(&mut self.toks);
        let Some(first) = toks.first() else {
            return (self.model, self.warnings);
        };
        if first.is_word("WITH") {
            self.warn("CTEs (WITH ...) are not represented in the visual builder");
            return (self.model, self.warnings);
        }
        if !first.is_word("SELECT") {
            self.warn("only SELECT statements can be shown in the visual builder");
            return (self.model, self.warnings);
        }

        // Clause boundaries at depth 0.
        let mut clauses: Vec<(Clause, usize, usize)> = Vec::new(); // kind, body start, end
        let mut depth = 0usize;
        let mut current = (Clause::Select, 1usize);
        let mut i = 1;
        let mut end = toks.len();
        while i < toks.len() {
            let t = toks[i];
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth = depth.saturating_sub(1);
            }
            if depth > 0 || t.kind != TokenKind::Word {
                i += 1;
                continue;
            }
            let next_by = toks.get(i + 1).is_some_and(|n| n.is_word("BY"));
            let found = match t.text.to_ascii_uppercase().as_str() {
                "FROM" => Some((Clause::From, 1)),
                "WHERE" => Some((Clause::Where, 1)),
                "GROUP" if next_by => Some((Clause::GroupBy, 2)),
                "HAVING" => Some((Clause::Having, 1)),
                "ORDER" if next_by => Some((Clause::OrderBy, 2)),
                "LIMIT" => Some((Clause::Limit, 1)),
                w @ ("OFFSET" | "FETCH" | "FOR" | "WINDOW" | "INTO" | "QUALIFY") => {
                    self.warn(format!(
                        "{w} is not represented in the visual builder and was ignored"
                    ));
                    Some((Clause::Other, 1))
                }
                w @ ("UNION" | "INTERSECT" | "EXCEPT") => {
                    self.warn(format!(
                        "{w} is not represented in the visual builder; only the first SELECT is shown"
                    ));
                    end = i;
                    break;
                }
                _ => None,
            };
            if let Some((kind, len)) = found {
                clauses.push((current.0, current.1, i));
                current = (kind, i + len);
                i += len;
            } else {
                i += 1;
            }
        }
        clauses.push((current.0, current.1.min(end), end));

        let mut seen = Vec::new();
        for (kind, start, stop) in clauses {
            if kind != Clause::Other && seen.contains(&kind) {
                self.warn("a clause appears twice; only the first is used");
                continue;
            }
            seen.push(kind);
            let body = &toks[start..stop.max(start)];
            match kind {
                Clause::Select => self.read_select(body),
                Clause::From => self.read_from(body),
                Clause::Where => {
                    self.model.where_clause = self.condition(body);
                }
                Clause::GroupBy => self.read_group_by(body),
                Clause::Having => {
                    self.model.having_clause = self.condition(body);
                }
                Clause::OrderBy => self.read_order_by(body),
                Clause::Limit => self.read_limit(body),
                Clause::Other => {}
            }
        }
        (self.model, self.warnings)
    }

    /// Identifier text: unquoted, and folded to lower case on PostgreSQL
    /// when it was not quoted (as the server does).
    fn ident(&self, t: &Tk) -> String {
        match t.kind {
            TokenKind::QuotedIdent | TokenKind::String if t.text.len() >= 2 => {
                let q = t.text.chars().next().unwrap_or('"');
                let inner = &t.text[q.len_utf8()..t.text.len() - 1];
                match q {
                    '[' => inner.to_string(),
                    q => inner.replace(&format!("{q}{q}"), &q.to_string()),
                }
            }
            _ if self.dialect == Dialect::Postgres => t.text.to_lowercase(),
            _ => t.text.to_string(),
        }
    }

    fn alias_token(&self, t: &Tk) -> bool {
        match t.kind {
            TokenKind::QuotedIdent => true,
            TokenKind::String => self.dialect == Dialect::MySql,
            TokenKind::Word => {
                t.is_name() && !NOT_ALIAS.iter().any(|w| t.text.eq_ignore_ascii_case(w))
            }
            _ => false,
        }
    }

    /// `name`, `q.name` or `s.q.name` (schema dropped), or `*` / `q.*`.
    fn column_ref(&mut self, toks: &[Tk]) -> Option<(Option<String>, String)> {
        let name = |t: &Tk| t.is_name() || t.is_punct("*");
        match toks {
            [c] if name(c) => Some((None, self.col_name(c))),
            [q, dot, c] if q.is_name() && dot.is_punct(".") && name(c) => {
                Some((Some(self.ident(q)), self.col_name(c)))
            }
            [s, d1, q, d2, c]
                if s.is_name()
                    && q.is_name()
                    && d1.is_punct(".")
                    && d2.is_punct(".")
                    && name(c) =>
            {
                self.warn(format!(
                    "schema qualifier of {} is not kept",
                    text_of(self.sql, toks)
                ));
                Some((Some(self.ident(q)), self.col_name(c)))
            }
            _ => None,
        }
    }

    fn col_name(&self, t: &Tk) -> String {
        if t.is_punct("*") {
            "*".to_string()
        } else {
            self.ident(t)
        }
    }

    /// A column reference or `AGG(column)`.
    fn column_or_aggregate(&mut self, toks: &[Tk]) -> Option<QbColumn> {
        let mut aggregate = None;
        let mut inner = toks;
        if let [f, open, rest @ .., close] = toks
            && f.kind == TokenKind::Word
            && open.is_punct("(")
            && close.is_punct(")")
            && matching_paren(toks, 1) == Some(toks.len() - 1)
        {
            aggregate = Some(AggregateFn::from_name(f.text)?);
            inner = rest;
        }
        let (table, column) = self.column_ref(inner)?;
        if column == "*" && aggregate.is_some_and(|a| a != AggregateFn::Count) {
            return None;
        }
        Some(QbColumn {
            table,
            column,
            alias: None,
            aggregate,
            group_by: false,
            sort: None,
            visible: true,
        })
    }

    fn read_select(&mut self, mut body: &[Tk]) {
        if body.first().is_some_and(|t| t.is_word("DISTINCT")) {
            self.model.distinct = true;
            body = &body[1..];
            if body.first().is_some_and(|t| t.is_word("ON")) {
                self.warn("DISTINCT ON is not represented; plain DISTINCT is used");
                let close = body
                    .iter()
                    .position(|t| t.is_punct("("))
                    .and_then(|o| matching_paren(body, o));
                body = close.map_or(&[][..], |c| &body[c + 1..]);
            }
        } else if body.first().is_some_and(|t| t.is_word("ALL")) {
            body = &body[1..];
        }
        if body.is_empty() {
            return;
        }
        for item in split_commas(body) {
            if item.is_empty() {
                self.warn("empty select item ignored");
                continue;
            }
            match self.select_item(item) {
                Some(c) => self.model.columns.push(c),
                None => self.warn(format!(
                    "select expression `{}` is not represented in the visual builder",
                    text_of(self.sql, item)
                )),
            }
        }
    }

    fn select_item(&mut self, item: &[Tk]) -> Option<QbColumn> {
        let n = item.len();
        if n >= 3 && item[n - 2].is_word("AS") && self.alias_token(&item[n - 1]) {
            let mut c = self.column_or_aggregate(&item[..n - 2])?;
            c.alias = Some(self.ident(&item[n - 1]));
            return Some(c);
        }
        if let Some(c) = self.column_or_aggregate(item) {
            return Some(c);
        }
        if n >= 2 && self.alias_token(&item[n - 1]) {
            let mut c = self.column_or_aggregate(&item[..n - 1])?;
            c.alias = Some(self.ident(&item[n - 1]));
            return Some(c);
        }
        None
    }

    /// `[schema.]name [[AS] alias]` at `toks[i..]`; returns the table and the
    /// index after it.
    fn table_ref(&mut self, toks: &[Tk], mut i: usize) -> (Option<QbTable>, usize) {
        let Some(first) = toks.get(i) else {
            return (None, i);
        };
        if first.is_punct("(") || first.is_word("LATERAL") || !first.is_name() {
            let what = text_of(self.sql, &toks[i..(i + 1).min(toks.len())]);
            self.warn(format!(
                "FROM item starting with `{what}` (subquery, function or nested join) is not represented"
            ));
            // Skip to the next comma or join keyword at depth 0.
            let mut depth = 0usize;
            while let Some(t) = toks.get(i) {
                if t.is_punct("(") {
                    depth += 1;
                } else if t.is_punct(")") {
                    depth = depth.saturating_sub(1);
                } else if depth == 0 && (t.is_punct(",") || is_join_start(t)) {
                    break;
                }
                i += 1;
            }
            return (None, i);
        }
        let mut schema = None;
        let mut name = self.ident(first);
        i += 1;
        if toks.get(i).is_some_and(|t| t.is_punct("."))
            && let Some(t) = toks.get(i + 1).filter(|t| t.is_name())
        {
            schema = Some(name);
            name = self.ident(t);
            i += 2;
        }
        if toks.get(i).is_some_and(|t| t.is_punct("(")) {
            self.warn(format!("table function {name}(...) is not represented"));
            let close = matching_paren(toks, i).unwrap_or(toks.len() - 1);
            i = close + 1;
        }
        let mut alias = None;
        if toks.get(i).is_some_and(|t| t.is_word("AS")) {
            if let Some(t) = toks.get(i + 1).filter(|t| self.alias_token(t)) {
                alias = Some(self.ident(t));
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some(t) = toks.get(i).filter(|t| self.alias_token(t)) {
            alias = Some(self.ident(t));
            i += 1;
        }
        (
            Some(QbTable {
                schema,
                name,
                alias,
            }),
            i,
        )
    }

    fn read_from(&mut self, toks: &[Tk]) {
        let (table, mut i) = self.table_ref(toks, 0);
        self.model.tables.extend(table);
        while i < toks.len() {
            if toks[i].is_punct(",") {
                let (table, next) = self.table_ref(toks, i + 1);
                self.model.tables.extend(table);
                i = next;
                continue;
            }
            // [NATURAL] [INNER | LEFT [OUTER] | RIGHT [OUTER] | FULL [OUTER] | CROSS] JOIN
            let mut kind = Some(JoinKind::Inner);
            let mut natural = false;
            let mut j = i;
            if toks[j].is_word("NATURAL") {
                natural = true;
                j += 1;
            }
            match toks.get(j) {
                Some(t) if t.is_word("INNER") => j += 1,
                Some(t) if t.is_word("LEFT") => (kind, j) = (Some(JoinKind::Left), j + 1),
                Some(t) if t.is_word("RIGHT") => (kind, j) = (Some(JoinKind::Right), j + 1),
                Some(t) if t.is_word("FULL") => (kind, j) = (Some(JoinKind::Full), j + 1),
                Some(t) if t.is_word("CROSS") => (kind, j) = (None, j + 1),
                _ => {}
            }
            if toks.get(j).is_some_and(|t| t.is_word("OUTER")) {
                j += 1;
            }
            if !toks.get(j).is_some_and(|t| t.is_word("JOIN")) {
                self.warn(format!(
                    "unexpected `{}` in FROM was ignored",
                    text_of(self.sql, &toks[i..])
                ));
                return;
            }
            if natural {
                self.warn("NATURAL JOIN is not represented; the join has no condition");
            }
            let (table, next) = self.table_ref(toks, j + 1);
            i = next;
            // Condition: up to the next comma or join keyword at depth 0.
            let mut cond: Option<(bool, usize, usize)> = None; // (using, start, end)
            if let Some(t) = toks.get(i)
                && (t.is_word("ON") || t.is_word("USING"))
            {
                let start = i + 1;
                let mut depth = 0usize;
                let mut k = start;
                while let Some(t) = toks.get(k) {
                    if t.is_punct("(") {
                        depth += 1;
                    } else if t.is_punct(")") {
                        depth = depth.saturating_sub(1);
                    } else if depth == 0 && (t.is_punct(",") || is_join_start(t)) {
                        break;
                    }
                    k += 1;
                }
                cond = Some((t.is_word("USING"), start, k));
                i = k;
            }
            let Some(table) = table else { continue };
            let q = table.qualifier().to_string();
            let prev_tables = self.model.tables.clone();
            self.model.tables.push(table);
            let Some(kind) = kind else {
                if cond.is_some() {
                    self.warn("CROSS JOIN condition ignored");
                }
                continue;
            };
            match cond {
                None if natural => {}
                None => self.warn(format!("join to {q} has no condition")),
                Some((true, s, e)) => self.using_join(&toks[s..e], kind, &q, &prev_tables),
                Some((false, s, e)) => self.on_join(&toks[s..e], kind, &q, &prev_tables),
            }
        }
    }

    fn using_join(&mut self, toks: &[Tk], kind: JoinKind, q: &str, prev: &[QbTable]) {
        let cols: Option<Vec<String>> = match toks {
            [open, inner @ .., close] if open.is_punct("(") && close.is_punct(")") => {
                split_commas(inner)
                    .into_iter()
                    .map(|c| match c {
                        [c] if c.is_name() => Some(self.ident(c)),
                        _ => None,
                    })
                    .collect()
            }
            _ => None,
        };
        match (cols, prev) {
            (Some(cols), [left]) => {
                for c in cols {
                    self.model.joins.push(QbJoin {
                        kind,
                        left_table: left.qualifier().to_string(),
                        left_column: c.clone(),
                        right_table: q.to_string(),
                        right_column: c,
                    });
                }
                self.warn("USING (...) was converted to an ON condition");
            }
            _ => self.warn(format!(
                "join to {q} USING {} is not represented",
                text_of(self.sql, toks)
            )),
        }
    }

    fn on_join(&mut self, toks: &[Tk], kind: JoinKind, q: &str, prev: &[QbTable]) {
        let mut structured = Vec::new();
        for part in split_logic(toks, "AND") {
            let Some(eq) = part.iter().position(|t| t.is_punct("=")) else {
                structured.clear();
                break;
            };
            // Both sides must be qualified columns, one of them on the joined table.
            let sides = (self.qualified(&part[..eq]), self.qualified(&part[eq + 1..]));
            let (Some(a), Some(b)) = sides else {
                structured.clear();
                break;
            };
            let is_new = |x: &(String, String)| x.0.eq_ignore_ascii_case(q);
            let is_prev = |x: &(String, String)| find_table(prev, &x.0).is_some();
            let (left, right) = if is_new(&b) && is_prev(&a) {
                (a, b)
            } else if is_new(&a) && is_prev(&b) {
                (b, a)
            } else {
                structured.clear();
                break;
            };
            structured.push(QbJoin {
                kind,
                left_table: left.0,
                left_column: left.1,
                right_table: right.0,
                right_column: right.1,
            });
        }
        if structured.is_empty() {
            self.model.raw_joins.push(QbRawJoin {
                kind,
                table: q.to_string(),
                on: text_of(self.sql, toks),
            });
        } else {
            self.model.joins.extend(structured);
        }
    }

    /// `q.col` exactly.
    fn qualified(&self, toks: &[Tk]) -> Option<(String, String)> {
        match toks {
            [q, dot, c] if q.is_name() && dot.is_punct(".") && c.is_name() => {
                Some((self.ident(q), self.ident(c)))
            }
            _ => None,
        }
    }

    fn condition(&mut self, toks: &[Tk]) -> Option<ConditionNode> {
        if toks.is_empty() {
            self.warn("empty condition ignored");
            return None;
        }
        Some(self.or_condition(toks))
    }

    fn or_condition(&self, toks: &[Tk]) -> ConditionNode {
        let parts = split_logic(toks, "OR");
        if parts.iter().any(|p| p.is_empty()) {
            return ConditionNode::Raw(text_of(self.sql, toks));
        }
        if parts.len() == 1 {
            return self.and_condition(toks);
        }
        ConditionNode::Group {
            op: LogicalOp::Or,
            children: parts.into_iter().map(|p| self.and_condition(p)).collect(),
        }
    }

    fn and_condition(&self, toks: &[Tk]) -> ConditionNode {
        let parts = split_logic(toks, "AND");
        if parts.iter().any(|p| p.is_empty()) {
            return ConditionNode::Raw(text_of(self.sql, toks));
        }
        if parts.len() == 1 {
            return self.leaf_condition(toks);
        }
        ConditionNode::Group {
            op: LogicalOp::And,
            children: parts.into_iter().map(|p| self.leaf_condition(p)).collect(),
        }
    }

    fn leaf_condition(&self, toks: &[Tk]) -> ConditionNode {
        // `( ... )` around a nested condition (not a subquery).
        if toks.len() >= 3
            && toks[0].is_punct("(")
            && matching_paren(toks, 0) == Some(toks.len() - 1)
            && !toks[1].is_word("SELECT")
            && !toks[1].is_word("WITH")
        {
            return self.or_condition(&toks[1..toks.len() - 1]);
        }
        self.predicate(toks)
            .unwrap_or_else(|| ConditionNode::Raw(text_of(self.sql, toks)))
    }

    /// `left <op> right` with a single comparison at the top level.
    fn predicate(&self, toks: &[Tk]) -> Option<ConditionNode> {
        if toks.first()?.is_word("NOT") || toks.first()?.is_word("EXISTS") {
            return None;
        }
        let mut depth = 0usize;
        for (i, t) in toks.iter().enumerate() {
            if t.is_punct("(") || t.is_word("CASE") {
                depth += 1;
                continue;
            }
            if t.is_punct(")") || t.is_word("END") {
                depth = depth.saturating_sub(1);
                continue;
            }
            if depth > 0 || i == 0 {
                continue;
            }
            let left = &toks[..i];
            // Operators made of touching punctuation: = <> != < <= > >= <=>
            // (Not the tail of another operator such as `->>` or `@>`.)
            let touches_punct = toks[i - 1].kind == TokenKind::Punct
                && toks[i - 1].end == t.start
                && !toks[i - 1].is_punct(")");
            if t.kind == TokenKind::Punct && touches_punct {
                continue;
            }
            if t.kind == TokenKind::Punct && matches!(t.text, "=" | "<" | ">" | "!") {
                let mut j = i + 1;
                while toks.get(j).is_some_and(|n| {
                    n.kind == TokenKind::Punct
                        && n.start == toks[j - 1].end
                        && matches!(n.text, "=" | "<" | ">")
                }) {
                    j += 1;
                }
                let op = &self.sql[t.start..toks[j - 1].end];
                if !matches!(op, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" | "<=>") {
                    return None;
                }
                let right = &toks[j..];
                if right.is_empty() {
                    return None;
                }
                return Some(self.pred(left, op, right));
            }
            if t.kind != TokenKind::Word {
                continue;
            }
            let next = toks.get(i + 1);
            let word = t.text.to_ascii_uppercase();
            match word.as_str() {
                "IS" => {
                    let rest = &toks[i + 1..];
                    return match rest {
                        [n] if n.is_word("NULL") => Some(self.pred(left, "IS NULL", &[])),
                        [a, n] if a.is_word("NOT") && n.is_word("NULL") => {
                            Some(self.pred(left, "IS NOT NULL", &[]))
                        }
                        _ => None,
                    };
                }
                "LIKE" | "ILIKE" | "IN" => {
                    let right = &toks[i + 1..];
                    return (!right.is_empty()).then(|| self.pred(left, &word, right));
                }
                "NOT"
                    if next.is_some_and(|n| {
                        n.is_word("LIKE") || n.is_word("ILIKE") || n.is_word("IN")
                    }) =>
                {
                    let op = format!("NOT {}", next?.text.to_ascii_uppercase());
                    let right = &toks[i + 2..];
                    return (!right.is_empty()).then(|| self.pred(left, &op, right));
                }
                "BETWEEN" | "NOT" => return None,
                _ => {}
            }
        }
        None
    }

    fn pred(&self, left: &[Tk], op: &str, right: &[Tk]) -> ConditionNode {
        ConditionNode::Predicate {
            left: text_of(self.sql, left),
            op: op.to_string(),
            right: text_of(self.sql, right),
        }
    }

    /// Index of the column `toks` refers to: a 1-based position among the
    /// visible columns, an output alias, or a matching column/aggregate.
    fn find_column(&mut self, toks: &[Tk], allow_alias: bool) -> Result<usize, Option<QbColumn>> {
        let cols = &self.model.columns;
        if let [n] = toks
            && n.kind == TokenKind::Word
            && let Ok(pos) = n.text.parse::<usize>()
        {
            let visible: Vec<usize> = (0..cols.len()).filter(|&i| cols[i].visible).collect();
            return pos
                .checked_sub(1)
                .and_then(|p| visible.get(p).copied())
                .ok_or(None);
        }
        if allow_alias
            && let [a] = toks
            && a.is_name()
        {
            let name = self.ident(a);
            if let Some(i) = cols.iter().position(|c| {
                c.alias
                    .as_deref()
                    .is_some_and(|al| al.eq_ignore_ascii_case(&name))
            }) {
                return Ok(i);
            }
        }
        let Some(wanted) = self.column_or_aggregate(toks) else {
            return Err(None);
        };
        let same = |c: &QbColumn, exact_table: bool| {
            c.aggregate == wanted.aggregate
                && c.column.eq_ignore_ascii_case(&wanted.column)
                && match (&c.table, &wanted.table) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    (None, None) => true,
                    _ => !exact_table,
                }
        };
        let cols = &self.model.columns;
        if let Some(i) = cols.iter().position(|c| same(c, true)) {
            return Ok(i);
        }
        let loose: Vec<usize> = (0..cols.len()).filter(|&i| same(&cols[i], false)).collect();
        match loose.as_slice() {
            [i] => Ok(*i),
            _ => Err(Some(wanted)),
        }
    }

    fn read_group_by(&mut self, toks: &[Tk]) {
        for item in split_commas(toks) {
            match self.find_column(item, true) {
                Ok(i) if self.model.columns[i].aggregate.is_none() => {
                    self.model.columns[i].group_by = true;
                }
                Err(Some(c)) if c.aggregate.is_none() && c.column != "*" => {
                    self.model.columns.push(QbColumn {
                        group_by: true,
                        visible: false,
                        ..c
                    });
                }
                _ => self.warn(format!(
                    "GROUP BY `{}` is not represented in the visual builder",
                    text_of(self.sql, item)
                )),
            }
        }
    }

    fn read_order_by(&mut self, toks: &[Tk]) {
        let mut last: Option<usize> = None;
        let mut reordered = false;
        for mut item in split_commas(toks) {
            if let [rest @ .., nulls, which] = item
                && nulls.is_word("NULLS")
                && (which.is_word("FIRST") || which.is_word("LAST"))
            {
                self.warn("NULLS FIRST/LAST is not represented");
                item = rest;
            }
            let mut dir = SortDir::Asc;
            if let [rest @ .., d] = item
                && (d.is_word("ASC") || d.is_word("DESC"))
            {
                if d.is_word("DESC") {
                    dir = SortDir::Desc;
                }
                item = rest;
            }
            let index = match self.find_column(item, true) {
                Ok(i) => i,
                Err(Some(c)) if c.column != "*" => {
                    self.model.columns.push(QbColumn {
                        visible: false,
                        ..c
                    });
                    self.model.columns.len() - 1
                }
                _ => {
                    self.warn(format!(
                        "ORDER BY `{}` is not represented in the visual builder",
                        text_of(self.sql, item)
                    ));
                    continue;
                }
            };
            if self.model.columns[index].sort.is_some() {
                self.warn("a column is sorted twice; only the first is kept");
                continue;
            }
            self.model.columns[index].sort = Some(dir);
            if last.is_some_and(|l| index < l) {
                reordered = true;
            }
            last = Some(index);
        }
        if reordered {
            self.warn("ORDER BY keys are applied in column order by the visual builder");
        }
    }

    fn read_limit(&mut self, toks: &[Tk]) {
        match toks {
            [n] if n.text.parse::<usize>().is_ok() => self.model.limit = n.text.parse().ok(),
            [a] if a.is_word("ALL") => {}
            [_, comma, n] if comma.is_punct(",") && n.text.parse::<usize>().is_ok() => {
                self.warn("the LIMIT offset is not represented and was ignored");
                self.model.limit = n.text.parse().ok();
            }
            _ => self.warn(format!(
                "LIMIT `{}` is not represented",
                text_of(self.sql, toks)
            )),
        }
    }
}

fn is_join_start(t: &Tk) -> bool {
    ["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL"]
        .iter()
        .any(|w| t.is_word(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_3_table_join_group_by_having_sql() {
        let model = QueryModel {
            distinct: false,
            tables: vec![
                QbTable {
                    schema: None,
                    name: "users".into(),
                    alias: Some("u".into()),
                },
                QbTable {
                    schema: None,
                    name: "orders".into(),
                    alias: Some("o".into()),
                },
                QbTable {
                    schema: None,
                    name: "items".into(),
                    alias: Some("i".into()),
                },
            ],
            joins: vec![
                QbJoin {
                    kind: JoinKind::Inner,
                    left_table: "u".into(),
                    left_column: "id".into(),
                    right_table: "o".into(),
                    right_column: "user_id".into(),
                },
                QbJoin {
                    kind: JoinKind::Left,
                    left_table: "o".into(),
                    left_column: "id".into(),
                    right_table: "i".into(),
                    right_column: "order_id".into(),
                },
            ],
            raw_joins: vec![],
            columns: vec![
                QbColumn {
                    table: Some("u".into()),
                    column: "name".into(),
                    alias: None,
                    aggregate: None,
                    group_by: true,
                    sort: Some(SortDir::Asc),
                    visible: true,
                },
                QbColumn {
                    table: Some("i".into()),
                    column: "id".into(),
                    alias: Some("item_count".into()),
                    aggregate: Some(AggregateFn::Count),
                    group_by: false,
                    sort: None,
                    visible: true,
                },
            ],
            where_clause: Some(ConditionNode::Predicate {
                left: "u.active".into(),
                op: "=".into(),
                right: "true".into(),
            }),
            having_clause: Some(ConditionNode::Predicate {
                left: "COUNT(i.id)".into(),
                op: ">".into(),
                right: "0".into(),
            }),
            limit: Some(100),
        };

        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.contains("INNER JOIN orders o ON u.id = o.user_id"));
        assert!(sql.contains("LEFT JOIN items i ON o.id = i.order_id"));
        assert!(sql.contains("GROUP BY u.name"));
        assert!(sql.contains("HAVING COUNT(i.id) > 0"));
        assert!(sql.contains("LIMIT 100"));
    }

    fn t(name: &str, alias: &str) -> QbTable {
        QbTable {
            schema: None,
            name: name.into(),
            alias: (!alias.is_empty()).then(|| alias.into()),
        }
    }

    fn col(table: &str, column: &str) -> QbColumn {
        QbColumn {
            table: (!table.is_empty()).then(|| table.into()),
            column: column.into(),
            alias: None,
            aggregate: None,
            group_by: false,
            sort: None,
            visible: true,
        }
    }

    fn join(kind: JoinKind, l: &str, lc: &str, r: &str, rc: &str) -> QbJoin {
        QbJoin {
            kind,
            left_table: l.into(),
            left_column: lc.into(),
            right_table: r.into(),
            right_column: rc.into(),
        }
    }

    fn pred(left: &str, op: &str, right: &str) -> ConditionNode {
        ConditionNode::Predicate {
            left: left.into(),
            op: op.into(),
            right: right.into(),
        }
    }

    #[test]
    fn regress_join_to_first_table_is_not_dropped() {
        let model = QueryModel {
            tables: vec![t("users", "u"), t("orders", "o")],
            joins: vec![join(JoinKind::Inner, "o", "user_id", "u", "id")],
            ..Default::default()
        };
        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.contains("JOIN orders o ON o.user_id = u.id"), "{sql}");
        assert!(!sql.contains(", orders"), "{sql}");
        // o LEFT JOIN u, emitted from u: becomes a RIGHT JOIN.
        let model = QueryModel {
            joins: vec![join(JoinKind::Left, "o", "user_id", "u", "id")],
            ..model
        };
        let sql = model.to_sql(Dialect::Postgres);
        assert!(
            sql.contains("FROM users u\nRIGHT JOIN orders o ON o.user_id = u.id"),
            "{sql}"
        );
    }

    #[test]
    fn joins_in_any_order_and_composite_keys() {
        // Tables listed a, c, b; joins b-a and c-b: b must come before c.
        let model = QueryModel {
            tables: vec![t("a", ""), t("c", ""), t("b", "")],
            joins: vec![
                join(JoinKind::Inner, "c", "b_id", "b", "id"),
                join(JoinKind::Left, "a", "id", "b", "a_id"),
                join(JoinKind::Left, "a", "k", "b", "k"),
            ],
            ..Default::default()
        };
        let (sql, warnings) = model.to_sql_with_warnings(Dialect::Postgres);
        assert_eq!(
            sql,
            "SELECT *\nFROM a\nLEFT JOIN b ON a.id = b.a_id AND a.k = b.k\nINNER JOIN c ON c.b_id = b.id"
        );
        assert!(warnings.is_empty(), "{warnings:?}");

        // Unknown tables are reported, unrelated tables cross joined.
        let model = QueryModel {
            tables: vec![t("a", ""), t("b", "")],
            joins: vec![join(JoinKind::Inner, "a", "id", "zz", "a_id")],
            ..Default::default()
        };
        let (sql, warnings) = model.to_sql_with_warnings(Dialect::Postgres);
        assert_eq!(sql, "SELECT *\nFROM a\nCROSS JOIN b");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("a.id = zz.a_id"));
    }

    #[test]
    fn regress_order_by_aggregate_uses_aggregate() {
        let mut agg = col("o", "id");
        agg.aggregate = Some(AggregateFn::Count);
        agg.sort = Some(SortDir::Desc);
        let mut grouped = col("u", "name");
        grouped.group_by = true;
        let model = QueryModel {
            tables: vec![t("users", "u"), t("orders", "o")],
            columns: vec![grouped, agg.clone()],
            ..Default::default()
        };
        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.contains("ORDER BY COUNT(o.id) DESC"), "{sql}");
        let mut aliased = agg;
        aliased.alias = Some("n".into());
        let model = QueryModel {
            columns: vec![model.columns[0].clone(), aliased],
            ..model
        };
        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.contains("ORDER BY n DESC"), "{sql}");
    }

    #[test]
    fn regress_empty_condition_groups_omitted() {
        let model = QueryModel {
            tables: vec![t("users", "u")],
            where_clause: Some(ConditionNode::Group {
                op: LogicalOp::And,
                children: vec![
                    pred("u.id", ">", "0"),
                    ConditionNode::Group {
                        op: LogicalOp::Or,
                        children: vec![ConditionNode::Group {
                            op: LogicalOp::And,
                            children: vec![],
                        }],
                    },
                ],
            }),
            having_clause: Some(ConditionNode::Group {
                op: LogicalOp::Or,
                children: vec![],
            }),
            ..Default::default()
        };
        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.ends_with("WHERE u.id > 0"), "{sql}");
    }

    #[test]
    fn raw_conditions_are_parenthesized_in_groups() {
        let node = ConditionNode::Group {
            op: LogicalOp::And,
            children: vec![
                ConditionNode::Raw("a = 1 OR b = 2".into()),
                pred("c", "=", "3"),
            ],
        };
        assert_eq!(node.to_sql(), "(a = 1 OR b = 2) AND c = 3");
    }

    #[test]
    fn round_trips_from_sql() {
        let sql = "SELECT u.id, u.name FROM users u JOIN orders o ON o.user_id = u.id WHERE u.active = true";
        let (model, unsupported) = QueryModel::from_sql(sql, Dialect::Postgres);
        assert!(unsupported.is_empty());
        assert_eq!(model.tables.len(), 2);
        assert_eq!(model.columns.len(), 2);
        assert_eq!(
            model.joins,
            vec![join(JoinKind::Inner, "u", "id", "o", "user_id")]
        );
        assert_eq!(model.where_clause, Some(pred("u.active", "=", "true")));
    }

    #[test]
    fn from_sql_reads_a_full_select() {
        let (m, w) = QueryModel::from_sql(
            "select\n  distinct u.id, count(o.id) AS n FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id > 1 GROUP BY u.id ORDER BY n LIMIT 5",
            Dialect::Postgres,
        );
        assert!(w.is_empty(), "{w:?}");
        assert!(m.distinct);
        assert_eq!(m.tables, vec![t("users", "u"), t("orders", "o")]);
        assert_eq!(
            m.joins,
            vec![join(JoinKind::Inner, "u", "id", "o", "user_id")]
        );
        let mut id = col("u", "id");
        id.group_by = true;
        let mut n = col("o", "id");
        n.aggregate = Some(AggregateFn::Count);
        n.alias = Some("n".into());
        n.sort = Some(SortDir::Asc);
        assert_eq!(m.columns, vec![id, n]);
        assert_eq!(m.where_clause, Some(pred("u.id", ">", "1")));
        assert_eq!(m.limit, Some(5));
    }

    #[test]
    fn from_sql_warns_about_what_it_cannot_represent() {
        let (m, w) =
            QueryModel::from_sql("WITH x AS (SELECT 1) SELECT * FROM x", Dialect::Postgres);
        assert_eq!(m, QueryModel::default());
        assert_eq!(w.len(), 1);

        let (m, w) = QueryModel::from_sql(
            "SELECT a + b AS s, c FROM t, (SELECT 1) sub WHERE NOT x OR y BETWEEN 1 AND 2 UNION SELECT 1",
            Dialect::Postgres,
        );
        assert_eq!(m.columns, vec![col("", "c")]);
        assert_eq!(m.tables, vec![t("t", "")]);
        assert_eq!(
            m.where_clause,
            Some(ConditionNode::Group {
                op: LogicalOp::Or,
                children: vec![
                    ConditionNode::Raw("NOT x".into()),
                    ConditionNode::Raw("y BETWEEN 1 AND 2".into()),
                ],
            })
        );
        assert_eq!(w.len(), 3, "{w:?}"); // expression, subquery, UNION

        // Complex ON kept as raw text.
        let (m, w) = QueryModel::from_sql(
            "SELECT * FROM a LEFT OUTER JOIN b ON b.x = a.x AND b.y > 1",
            Dialect::MySql,
        );
        assert!(w.is_empty(), "{w:?}");
        assert!(m.joins.is_empty());
        assert_eq!(
            m.raw_joins,
            vec![QbRawJoin {
                kind: JoinKind::Left,
                table: "b".into(),
                on: "b.x = a.x AND b.y > 1".into(),
            }]
        );
    }

    #[test]
    fn from_sql_predicates() {
        let (m, w) = QueryModel::from_sql(
            "SELECT * FROM t WHERE t.data->>'k' >= 'v' AND x <> 1 AND y @> z AND (a IS NOT NULL OR b NOT LIKE 'q%')",
            Dialect::Postgres,
        );
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(
            m.where_clause,
            Some(ConditionNode::Group {
                op: LogicalOp::And,
                children: vec![
                    pred("t.data->>'k'", ">=", "'v'"),
                    pred("x", "<>", "1"),
                    ConditionNode::Raw("y @> z".into()),
                    ConditionNode::Group {
                        op: LogicalOp::Or,
                        children: vec![pred("a", "IS NOT NULL", ""), pred("b", "NOT LIKE", "'q%'"),],
                    },
                ],
            })
        );
    }

    #[test]
    fn from_sql_never_panics_on_prefixes() {
        let samples = [
            "SELECT DISTINCT ON (a) a.x AS \"X y\", count(*) n, max(b.y) FROM s.a AS a LEFT JOIN b ON (a.id = b.id) CROSS JOIN c NATURAL JOIN d JOIN e USING (id, k) WHERE (a.x = 1 OR a.y IN (1, 2)) AND a.z IS NOT NULL AND CASE WHEN a AND b THEN 1 END = 1 GROUP BY 1, a.q HAVING count(*) > 1 ORDER BY 2 DESC NULLS LAST, a.w LIMIT 10, 5; SELECT 2",
            "select `a`.`b` from `t` `x` where `x`.`b` <=> 'q' limit 1 offset 2",
            "SELECT f(x) FROM generate_series(1, 3) g, LATERAL (SELECT 1) l",
        ];
        for s in samples {
            for (end, _) in s.char_indices().chain([(s.len(), ' ')]) {
                for d in [
                    Dialect::Generic,
                    Dialect::Postgres,
                    Dialect::MySql,
                    Dialect::Sqlite,
                ] {
                    let (m, _) = QueryModel::from_sql(&s[..end], d);
                    let _ = m.to_sql_with_warnings(d);
                }
            }
        }
    }

    /// `from_sql(model.to_sql())` reproduces the model.
    #[test]
    fn model_round_trips_through_sql() {
        let mut models = Vec::new();

        models.push((
            Dialect::Postgres,
            QueryModel {
                tables: vec![t("users", "u")],
                columns: vec![col("u", "id"), col("u", "name")],
                where_clause: Some(pred("u.active", "=", "true")),
                limit: Some(10),
                ..Default::default()
            },
        ));

        let mut name = col("u", "name");
        name.group_by = true;
        name.sort = Some(SortDir::Asc);
        let mut count = col("i", "id");
        count.aggregate = Some(AggregateFn::Count);
        count.alias = Some("item_count".into());
        count.sort = Some(SortDir::Desc);
        models.push((
            Dialect::Postgres,
            QueryModel {
                tables: vec![t("users", "u"), t("orders", "o"), t("items", "i")],
                joins: vec![
                    join(JoinKind::Inner, "u", "id", "o", "user_id"),
                    join(JoinKind::Left, "o", "id", "i", "order_id"),
                    join(JoinKind::Left, "o", "shop", "i", "shop"),
                ],
                columns: vec![name, count],
                where_clause: Some(ConditionNode::Group {
                    op: LogicalOp::And,
                    children: vec![
                        pred("u.id", ">", "0"),
                        ConditionNode::Group {
                            op: LogicalOp::Or,
                            children: vec![
                                pred("u.name", "LIKE", "'a%'"),
                                pred("u.email", "IS NULL", ""),
                                pred("u.kind", "NOT IN", "(1, 2)"),
                            ],
                        },
                    ],
                }),
                having_clause: Some(pred("COUNT(i.id)", ">", "1")),
                limit: Some(100),
                ..Default::default()
            },
        ));

        models.push((
            Dialect::Postgres,
            QueryModel {
                tables: vec![t("a", ""), t("b", "")],
                raw_joins: vec![QbRawJoin {
                    kind: JoinKind::Full,
                    table: "b".into(),
                    on: "b.x = a.x AND b.y > 1".into(),
                }],
                columns: vec![col("", "*")],
                where_clause: Some(ConditionNode::Group {
                    op: LogicalOp::Or,
                    children: vec![
                        ConditionNode::Raw("EXISTS (SELECT 1 FROM c WHERE c.id = a.id)".into()),
                        ConditionNode::Raw("a.v BETWEEN 1 AND 5".into()),
                    ],
                }),
                ..Default::default()
            },
        ));

        let mut top = col("", "Score");
        top.aggregate = Some(AggregateFn::Max);
        top.alias = Some("Top Score".into());
        let mut first = col("", "First Name");
        first.group_by = true;
        models.push((
            Dialect::MySql,
            QueryModel {
                distinct: true,
                tables: vec![QbTable {
                    schema: Some("app".into()),
                    name: "User Data".into(),
                    alias: None,
                }],
                columns: vec![first, top],
                ..Default::default()
            },
        ));

        let mut hidden = col("t", "b");
        hidden.visible = false;
        hidden.sort = Some(SortDir::Desc);
        let mut hidden_group = col("t", "c");
        hidden_group.visible = false;
        hidden_group.group_by = true;
        let mut a = col("t", "a");
        a.group_by = true;
        models.push((
            Dialect::Sqlite,
            QueryModel {
                tables: vec![t("t", ""), t("other", "x")],
                columns: vec![a, hidden_group, hidden],
                ..Default::default()
            },
        ));

        for (d, model) in models {
            let (sql, warnings) = model.to_sql_with_warnings(d);
            assert!(warnings.is_empty(), "{warnings:?}");
            let (back, warnings) = QueryModel::from_sql(&sql, d);
            assert!(warnings.is_empty(), "{sql}\n{warnings:?}");
            assert_eq!(back, model, "{sql}");
        }
    }

    #[test]
    fn full_join_is_flagged_on_mysql() {
        let mut m = QueryModel::default();
        for name in ["a", "b"] {
            m.tables.push(QbTable {
                schema: None,
                name: name.into(),
                alias: None,
            });
        }
        m.joins.push(QbJoin {
            kind: JoinKind::Full,
            left_table: "a".into(),
            left_column: "id".into(),
            right_table: "b".into(),
            right_column: "a_id".into(),
        });
        let (sql, warnings) = m.to_sql_with_warnings(Dialect::MySql);
        assert!(sql.contains("FULL JOIN b ON a.id = b.a_id"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("FULL JOIN"));
        assert!(m.to_sql_with_warnings(Dialect::Postgres).1.is_empty());
    }
}
