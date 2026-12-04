//! SQLite introspection through `sqlite_master` and the table-valued pragma
//! functions (`pragma_table_xinfo`, `pragma_index_list`, `pragma_index_xinfo`,
//! `pragma_foreign_key_list`), each joined to `sqlite_master` so that every
//! object kind costs one query. `schema` is `main`, `temp` or an attached
//! database name; it is passed as the pragma functions' schema argument.
//!
//! Covers:
//! - tables (internal `sqlite_*` tables and virtual tables are left out);
//! - columns: declared type as written, NOT NULL (an `INTEGER PRIMARY KEY`
//!   rowid alias is never nullable), default as written; `auto_increment`
//!   only for an `INTEGER PRIMARY KEY` declared `AUTOINCREMENT` (a plain
//!   rowid alias also auto-assigns, but is reported as is);
//! - primary key (key order from `pk`), unique constraints (indexes with
//!   origin `u`), foreign keys (grouped by `id`, ordered by `seq`; an empty
//!   `to` column means the parent's primary key);
//! - indexes created with `CREATE INDEX` (origin `c`), except partial and
//!   expression indexes;
//! - constraint names, CHECK constraints and comments are not in any pragma:
//!   they are parsed from the `CREATE TABLE` text with a tokenizer.
//!   `[CONSTRAINT name] CHECK (expr)` at table or column level gives a check
//!   (expression as written); `CONSTRAINT name` before a primary key, unique
//!   or foreign key names it (matched by columns), otherwise the name is
//!   empty. Comments follow the convention of `tabula_meta`'s DDL generator:
//!   a `-- text` comment on the line of `CREATE TABLE x (` is the table
//!   comment, one at the end of a column definition's line is the column
//!   comment. Text that cannot be parsed simply yields no names / checks;
//! - views (`definition` is the text after `AS` of the `CREATE VIEW`
//!   statement) and triggers (the stored `CREATE TRIGGER` text).
//!
//! SQLite has no sequences or routines. Generated columns are reported as
//! plain columns without a default.

use std::collections::BTreeMap;

use tabula_core::{Connection, DriverKind, Result};
use tabula_meta::{Column, Constraint, ConstraintKind, Index, SchemaObjects, Table, Trigger, View};
use tabula_sql::{Dialect, Lexer, Token, TokenKind};

use crate::{boolean, find_table, finish_table, int, opt_text, query, quote_literal, text};

fn lit(s: &str) -> String {
    quote_literal(DriverKind::Sqlite, s)
}

/// `"schema".sqlite_master`.
fn master(schema: &str) -> String {
    format!(
        "{}.sqlite_master",
        tabula_meta::quote_ident(Dialect::Sqlite, schema)
    )
}

pub(crate) async fn schema(conn: &dyn Connection, schema: &str) -> Result<SchemaObjects> {
    let tables = tables(conn, schema, None).await?;
    let rows = query(
        conn,
        &format!(
            "SELECT type, name, tbl_name, sql FROM {} WHERE type IN ('view', 'trigger')
             AND sql IS NOT NULL",
            master(schema)
        ),
    )
    .await?;
    let mut views = Vec::new();
    let mut triggers = Vec::new();
    for r in &rows {
        let sql = text(r, 3);
        if text(r, 0) == "view" {
            views.push(View {
                name: text(r, 1),
                materialized: false,
                definition: view_body(&sql),
            });
        } else {
            triggers.push(Trigger {
                name: text(r, 1),
                table: text(r, 2),
                definition: sql,
            });
        }
    }
    views.sort_by(|a, b| a.name.cmp(&b.name));
    triggers.sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    Ok(SchemaObjects {
        schema: schema.to_string(),
        tables,
        views,
        sequences: Vec::new(),
        routines: Vec::new(),
        triggers,
    })
}

pub(crate) async fn tables(
    conn: &dyn Connection,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<Table>> {
    let m = master(schema);
    let s = lit(schema);
    let filter = only
        .map(|t| format!(" AND m.name = {}", lit(t)))
        .unwrap_or_default();
    let from = format!(
        "FROM {m} m WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
           AND m.sql NOT LIKE 'CREATE VIRTUAL%'{filter}"
    );
    // The pragma functions are joined in FROM, so the WHERE goes after them.
    let joined = |pragma: &str| from.replacen(" m WHERE", &format!(" m JOIN {pragma} WHERE"), 1);

    let table_rows = query(conn, &format!("SELECT m.name, m.sql {from}")).await?;
    let mut parsed: BTreeMap<String, ParsedTable> = BTreeMap::new();
    let mut tables: Vec<Table> = table_rows
        .iter()
        .map(|r| {
            let name = text(r, 0);
            let p = parse_create_table(&text(r, 1));
            let comment = p.table_comment.clone();
            parsed.insert(name.clone(), p);
            Table {
                name,
                columns: Vec::new(),
                indexes: Vec::new(),
                constraints: Vec::new(),
                comment,
            }
        })
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    if tables.is_empty() {
        return Ok(tables);
    }

    // Columns; `pk` is the 1-based position in the primary key. hidden = 1 is
    // a hidden virtual-table column; 2 / 3 are generated columns.
    let col_rows = query(
        conn,
        &format!(
            "SELECT m.name, p.name, p.type, p.\"notnull\", p.dflt_value, p.pk, p.hidden {}
             ORDER BY m.name, p.cid",
            joined(&format!("pragma_table_xinfo(m.name, {s}) p"))
        ),
    )
    .await?;
    let mut pks: BTreeMap<usize, Vec<(i64, String)>> = BTreeMap::new();
    for r in &col_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let hidden = int(r, 6);
        if hidden == 1 {
            continue;
        }
        let name = text(r, 1);
        let pk = int(r, 5);
        if pk > 0 {
            pks.entry(ix).or_default().push((pk, name.clone()));
        }
        let comment = parsed
            .get(&tables[ix].name)
            .and_then(|p| p.column_comments.get(&name.to_lowercase()).cloned());
        tables[ix].columns.push(Column {
            name,
            type_name: text(r, 2),
            nullable: !boolean(r, 3),
            default: opt_text(r, 4)
                .filter(|_| hidden == 0)
                .map(|d| default_expr(&d)),
            primary_key: false,
            auto_increment: false,
            comment,
        });
    }
    for (ix, mut cols) in pks {
        cols.sort();
        let columns: Vec<String> = cols.into_iter().map(|(_, n)| n).collect();
        let table = &mut tables[ix];
        let p = &parsed[&table.name];
        if let [only_col] = columns.as_slice()
            && let Some(col) = table.columns.iter_mut().find(|c| &c.name == only_col)
            && col.type_name.eq_ignore_ascii_case("INTEGER")
        {
            // A rowid alias cannot hold NULL.
            col.nullable = false;
            col.auto_increment = p
                .autoincrement_column
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(only_col));
        }
        let name = p.name_for(ParsedKind::PrimaryKey, &columns);
        table.constraints.push(Constraint {
            name,
            kind: ConstraintKind::PrimaryKey { columns },
        });
    }

    // Indexes and unique constraints; key columns only (`key = 1`), and a NULL
    // name is an expression (or the rowid).
    let idx_rows = query(
        conn,
        &format!(
            "SELECT m.name, il.name, il.\"unique\", il.origin, il.partial, ii.name {}
               AND ii.key = 1
             ORDER BY m.name, il.name, ii.seqno",
            joined(&format!(
                "pragma_index_list(m.name, {s}) il JOIN pragma_index_xinfo(il.name, {s}) ii"
            ))
        ),
    )
    .await?;
    let mut indexes: BTreeMap<(usize, String), RawIndex> = BTreeMap::new();
    for r in &idx_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let entry = indexes.entry((ix, text(r, 1))).or_insert_with(|| RawIndex {
            unique: boolean(r, 2),
            origin: text(r, 3),
            partial: boolean(r, 4),
            columns: Some(Vec::new()),
        });
        match (opt_text(r, 5), &mut entry.columns) {
            (Some(col), Some(cols)) => cols.push(col),
            _ => entry.columns = None,
        }
    }
    for ((ix, name), raw) in indexes {
        let RawIndex {
            unique,
            origin,
            partial,
            columns,
        } = raw;
        let Some(columns) = columns else { continue };
        let table = &mut tables[ix];
        match origin.as_str() {
            "u" => {
                let cname = parsed[&table.name].name_for(ParsedKind::Unique, &columns);
                table.constraints.push(Constraint {
                    name: cname,
                    kind: ConstraintKind::Unique { columns },
                });
            }
            "c" if !partial => table.indexes.push(Index {
                name,
                columns,
                unique,
            }),
            _ => {}
        }
    }

    // Foreign keys, one row per column pair.
    let fk_rows = query(
        conn,
        &format!(
            "SELECT m.name, fk.id, fk.\"table\", fk.\"from\", fk.\"to\" {}
             ORDER BY m.name, fk.id, fk.seq",
            joined(&format!("pragma_foreign_key_list(m.name, {s}) fk"))
        ),
    )
    .await?;
    let mut fks: BTreeMap<(usize, i64), RawForeignKey> = BTreeMap::new();
    for r in &fk_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let entry = fks.entry((ix, int(r, 1))).or_insert_with(|| RawForeignKey {
            parent: text(r, 2),
            columns: Vec::new(),
            to: Vec::new(),
        });
        entry.columns.push(text(r, 3));
        entry.to.push(opt_text(r, 4).filter(|s| !s.is_empty()));
    }
    for (
        (ix, _),
        RawForeignKey {
            parent,
            columns,
            to,
        },
    ) in fks
    {
        let ref_columns = if to.iter().all(Option::is_some) {
            to.into_iter().flatten().collect()
        } else {
            parent_pk(conn, schema, &tables, &parent).await?
        };
        let table = &mut tables[ix];
        let name = parsed[&table.name].name_for(ParsedKind::ForeignKey, &columns);
        table.constraints.push(Constraint {
            name,
            kind: ConstraintKind::ForeignKey {
                columns,
                ref_schema: None,
                ref_table: parent,
                ref_columns,
            },
        });
    }

    for t in &mut tables {
        for c in &parsed[&t.name].constraints {
            if let ParsedKind::Check(expression) = &c.kind {
                t.constraints.push(Constraint {
                    name: c.name.clone().unwrap_or_default(),
                    kind: ConstraintKind::Check {
                        expression: expression.clone(),
                    },
                });
            }
        }
        finish_table(t);
    }
    Ok(tables)
}

/// One index from `pragma_index_list`, with its key columns (`None` when one
/// of them is an expression).
struct RawIndex {
    unique: bool,
    origin: String,
    partial: bool,
    columns: Option<Vec<String>>,
}

/// One foreign key from `pragma_foreign_key_list`; `to` is `None` where the
/// parent column is omitted (the parent's primary key).
struct RawForeignKey {
    parent: String,
    columns: Vec<String>,
    to: Vec<Option<String>>,
}

/// `dflt_value` as a SQL expression. SQLite reports an expression default
/// without the parentheses its syntax requires (`DEFAULT (datetime('now'))`
/// reads back as `datetime('now')`), so anything but a literal is wrapped.
fn default_expr(raw: &str) -> String {
    let t = Toks::new(raw);
    let sig: Vec<usize> = (0..t.toks.len())
        .filter(|&i| !t.toks[i].is_trivia())
        .collect();
    let unsigned = raw.trim().trim_start_matches(['-', '+']);
    let number = unsigned.parse::<f64>().is_ok()
        || unsigned
            .strip_prefix("0x")
            .or_else(|| unsigned.strip_prefix("0X"))
            .is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()));
    let literal = number
        || match sig.as_slice() {
            [i] => {
                let w = t.text(*i).to_ascii_uppercase();
                t.toks[*i].kind == TokenKind::String
                    || [
                        "NULL",
                        "TRUE",
                        "FALSE",
                        "CURRENT_TIME",
                        "CURRENT_DATE",
                        "CURRENT_TIMESTAMP",
                    ]
                    .contains(&w.as_str())
            }
            // A blob literal, lexed as `X` + string.
            [a, b] => t.text(*a).eq_ignore_ascii_case("x") && t.toks[*b].kind == TokenKind::String,
            _ => false,
        };
    if literal || (raw.starts_with('(') && t.matching(0) == Some(t.toks.len() - 1)) {
        raw.to_string()
    } else {
        format!("({raw})")
    }
}

/// Primary key columns of `parent`, for a foreign key that omits them.
async fn parent_pk(
    conn: &dyn Connection,
    schema: &str,
    tables: &[Table],
    parent: &str,
) -> Result<Vec<String>> {
    if let Some(ix) = tables
        .iter()
        .position(|t| t.name.eq_ignore_ascii_case(parent))
        && let Some(pk) = tables[ix].constraints.iter().find_map(|c| match &c.kind {
            ConstraintKind::PrimaryKey { columns } => Some(columns.clone()),
            _ => None,
        })
    {
        return Ok(pk);
    }
    let rows = query(
        conn,
        &format!(
            "SELECT name FROM pragma_table_xinfo({}, {}) WHERE pk > 0 ORDER BY pk",
            lit(parent),
            lit(schema)
        ),
    )
    .await?;
    Ok(rows.iter().map(|r| text(r, 0)).collect())
}

// ---------------------------------------------------------------------------
// CREATE TABLE / CREATE VIEW text parsing.

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedKind {
    PrimaryKey,
    Unique,
    ForeignKey,
    Check(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedConstraint {
    name: Option<String>,
    kind: ParsedKind,
    /// Constrained columns (empty for a check).
    columns: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ParsedTable {
    table_comment: Option<String>,
    /// Lower-cased column name -> comment.
    column_comments: BTreeMap<String, String>,
    autoincrement_column: Option<String>,
    constraints: Vec<ParsedConstraint>,
}

impl ParsedTable {
    /// Name of the parsed constraint of `kind` on exactly `columns`
    /// (case-insensitive), or empty.
    fn name_for(&self, kind: ParsedKind, columns: &[String]) -> String {
        self.constraints
            .iter()
            .find(|c| {
                c.kind == kind
                    && c.columns.len() == columns.len()
                    && c.columns
                        .iter()
                        .zip(columns)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            })
            .and_then(|c| c.name.clone())
            .unwrap_or_default()
    }
}

/// Unquote `"x"`, `` `x` ``, `[x]` or `'x'`; bare words are returned as is.
fn unquote(raw: &str) -> String {
    let b = raw.as_bytes();
    if raw.len() >= 2 {
        let (first, last) = (b[0], b[raw.len() - 1]);
        let inner = &raw[1..raw.len() - 1];
        match (first, last) {
            (b'"', b'"') => return inner.replace("\"\"", "\""),
            (b'`', b'`') => return inner.replace("``", "`"),
            (b'\'', b'\'') => return inner.replace("''", "'"),
            (b'[', b']') => return inner.to_string(),
            _ => {}
        }
    }
    raw.to_string()
}

fn comment_text(raw: &str) -> Option<String> {
    raw.strip_prefix("--")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

struct Toks<'a> {
    src: &'a str,
    toks: Vec<Token>,
}

impl<'a> Toks<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            toks: Lexer::new(src, Dialect::Sqlite).collect(),
        }
    }

    fn text(&self, i: usize) -> &'a str {
        self.toks[i].text(self.src)
    }

    fn is_punct(&self, i: usize, p: &str) -> bool {
        self.toks[i].kind == TokenKind::Punct && self.text(i) == p
    }

    fn is_word(&self, i: usize, w: &str) -> bool {
        self.toks[i].is_word(self.src, w)
    }

    /// Index of the next significant token at or after `i`, before `end`.
    fn next_sig(&self, mut i: usize, end: usize) -> Option<usize> {
        while i < end {
            if !self.toks[i].is_trivia() {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Index of the `)` matching the `(` at `open`.
    fn matching(&self, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for i in open..self.toks.len() {
            if self.is_punct(i, "(") {
                depth += 1;
            } else if self.is_punct(i, ")") {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        None
    }

    /// A `-- comment` on the same line, right after token `i` (skipping one
    /// comma).
    fn trailing_comment(&self, i: usize) -> Option<String> {
        let mut j = i + 1;
        let mut comma = false;
        while j < self.toks.len() {
            let t = &self.toks[j];
            match t.kind {
                TokenKind::Whitespace if self.text(j).contains('\n') => return None,
                TokenKind::Whitespace => {}
                TokenKind::Comment => return comment_text(self.text(j)),
                TokenKind::Punct if self.text(j) == "," && !comma => comma = true,
                _ => return None,
            }
            j += 1;
        }
        None
    }

    /// Column names of a parenthesised list starting at `open`: the first
    /// word of each comma-separated element (drops COLLATE / ASC / DESC).
    fn name_list(&self, open: usize) -> (Vec<String>, usize) {
        let Some(close) = self.matching(open) else {
            return (Vec::new(), self.toks.len());
        };
        let mut names = Vec::new();
        let mut expect = true;
        let mut depth = 0usize;
        for i in open + 1..close {
            if self.toks[i].is_trivia() {
                continue;
            }
            if self.is_punct(i, "(") {
                depth += 1;
            } else if self.is_punct(i, ")") {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && self.is_punct(i, ",") {
                expect = true;
            } else if expect && depth == 0 {
                names.push(unquote(self.text(i)));
                expect = false;
            }
        }
        (names, close)
    }

    /// Source text strictly between tokens `open` and `close`, trimmed.
    fn between(&self, open: usize, close: usize) -> String {
        self.src[self.toks[open].range.end..self.toks[close].range.start]
            .trim()
            .to_string()
    }
}

/// Parse the parts of a `CREATE TABLE` statement that no pragma reports.
fn parse_create_table(sql: &str) -> ParsedTable {
    let t = Toks::new(sql);
    let mut out = ParsedTable::default();
    let Some(open) = (0..t.toks.len()).find(|&i| t.is_punct(i, "(")) else {
        return out;
    };
    let Some(close) = t.matching(open) else {
        return out;
    };
    // Table comment: `CREATE TABLE x ( -- text`.
    let mut j = open + 1;
    while j < close {
        match t.toks[j].kind {
            TokenKind::Whitespace if t.text(j).contains('\n') => break,
            TokenKind::Whitespace => j += 1,
            TokenKind::Comment => {
                out.table_comment = comment_text(t.text(j));
                break;
            }
            _ => break,
        }
    }

    // Split the body into items at top-level commas.
    let mut items: Vec<(usize, usize)> = Vec::new();
    let mut start = open + 1;
    let mut depth = 0usize;
    for i in open + 1..close {
        if t.is_punct(i, "(") {
            depth += 1;
        } else if t.is_punct(i, ")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_punct(i, ",") {
            items.push((start, i));
            start = i + 1;
        }
    }
    items.push((start, close));

    for (start, end) in items {
        let Some(first) = t.next_sig(start, end) else {
            continue;
        };
        let table_level = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
            .iter()
            .any(|w| t.is_word(first, w));
        if table_level {
            parse_constraints(&t, first, end, None, &mut out);
        } else {
            let column = unquote(t.text(first));
            let last_sig = (first..end).rev().find(|&i| !t.toks[i].is_trivia());
            if let Some(comment) = last_sig.and_then(|i| t.trailing_comment(i)) {
                out.column_comments.insert(column.to_lowercase(), comment);
            }
            if (first + 1..end).any(|i| t.is_word(i, "AUTOINCREMENT")) {
                out.autoincrement_column = Some(column.clone());
            }
            parse_constraints(&t, first + 1, end, Some(&column), &mut out);
        }
    }
    out
}

/// Constraint clauses in tokens `i..end`; `column` is set for column-level
/// constraints (whose columns are implicit).
fn parse_constraints(
    t: &Toks,
    mut i: usize,
    end: usize,
    column: Option<&str>,
    out: &mut ParsedTable,
) {
    let mut name: Option<String> = None;
    let implicit = || column.map(|c| vec![c.to_string()]).unwrap_or_default();
    while let Some(k) = t.next_sig(i, end) {
        i = k + 1;
        if t.is_punct(k, "(") {
            // Skip nested parentheses (types, defaults...).
            i = t.matching(k).map_or(end, |c| c + 1);
            continue;
        }
        if t.is_word(k, "CONSTRAINT") {
            if let Some(n) = t.next_sig(i, end) {
                name = Some(unquote(t.text(n)));
                i = n + 1;
            }
            continue;
        }
        let kind_and_cols = if t.is_word(k, "CHECK") {
            let Some(open) = t.next_sig(i, end).filter(|&o| t.is_punct(o, "(")) else {
                continue;
            };
            let Some(close) = t.matching(open) else {
                return;
            };
            i = close + 1;
            Some((ParsedKind::Check(t.between(open, close)), Vec::new()))
        } else if t.is_word(k, "PRIMARY") || t.is_word(k, "UNIQUE") || t.is_word(k, "FOREIGN") {
            let kind = if t.is_word(k, "PRIMARY") {
                ParsedKind::PrimaryKey
            } else if t.is_word(k, "UNIQUE") {
                ParsedKind::Unique
            } else {
                ParsedKind::ForeignKey
            };
            let mut j = i;
            if !t.is_word(k, "UNIQUE")
                && let Some(key) = t.next_sig(j, end).filter(|&n| t.is_word(n, "KEY"))
            {
                j = key + 1;
            }
            match t.next_sig(j, end).filter(|&o| t.is_punct(o, "(")) {
                Some(open) if column.is_none() => {
                    let (cols, close) = t.name_list(open);
                    i = close + 1;
                    Some((kind, cols))
                }
                _ => {
                    i = j;
                    Some((kind, implicit()))
                }
            }
        } else if t.is_word(k, "REFERENCES") && column.is_some() {
            Some((ParsedKind::ForeignKey, implicit()))
        } else {
            None
        };
        if let Some((kind, columns)) = kind_and_cols {
            out.constraints.push(ParsedConstraint {
                name: name.take(),
                kind,
                columns,
            });
        }
    }
}

/// The query of a `CREATE VIEW` statement: everything after its first
/// top-level `AS`.
fn view_body(sql: &str) -> String {
    let t = Toks::new(sql);
    let mut depth = 0usize;
    for i in 0..t.toks.len() {
        if t.is_punct(i, "(") {
            depth += 1;
        } else if t.is_punct(i, ")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_word(i, "AS") {
            return sql[t.toks[i].range.end..].trim().to_string();
        }
    }
    sql.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_checks_and_comments() {
        let sql = "CREATE TABLE \"t\" ( -- the table
    \"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, -- row id
    \"a\" TEXT CONSTRAINT a_chk CHECK (length(a) > 0) UNIQUE,
    b INT REFERENCES p, -- it's b
    \"c,d\" TEXT DEFAULT (lower('x,y')),
    CONSTRAINT \"u_ab\" UNIQUE (\"a\" COLLATE nocase, b),
    CHECK (b <> 2),
    CONSTRAINT fk_x FOREIGN KEY (b, \"c,d\") REFERENCES p (x, y) -- last
)";
        let p = parse_create_table(sql);
        assert_eq!(p.table_comment.as_deref(), Some("the table"));
        assert_eq!(
            p.column_comments.get("id").map(String::as_str),
            Some("row id")
        );
        assert_eq!(
            p.column_comments.get("b").map(String::as_str),
            Some("it's b")
        );
        assert_eq!(p.column_comments.len(), 2, "{:?}", p.column_comments);
        assert_eq!(p.autoincrement_column.as_deref(), Some("id"));
        let cols = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(p.name_for(ParsedKind::Unique, &cols(&["a", "b"])), "u_ab");
        assert_eq!(p.name_for(ParsedKind::Unique, &cols(&["a"])), "");
        assert_eq!(
            p.name_for(ParsedKind::ForeignKey, &cols(&["b", "c,d"])),
            "fk_x"
        );
        let checks: Vec<(Option<String>, String)> = p
            .constraints
            .iter()
            .filter_map(|c| match &c.kind {
                ParsedKind::Check(e) => Some((c.name.clone(), e.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            checks,
            vec![
                (Some("a_chk".into()), "length(a) > 0".into()),
                (None, "b <> 2".into())
            ]
        );
    }

    #[test]
    fn expression_defaults_get_parentheses() {
        for lit in [
            "'a''b'",
            "0",
            "-1.5",
            "NULL",
            "current_timestamp",
            "X'00ff'",
            "1e3",
            "0x1F",
        ] {
            assert_eq!(default_expr(lit), lit);
        }
        assert_eq!(default_expr("datetime('now')"), "(datetime('now'))");
        assert_eq!(default_expr("1 + 2"), "(1 + 2)");
        assert_eq!(default_expr("(1 + 2)"), "(1 + 2)");
        assert_eq!(default_expr("(1) + (2)"), "((1) + (2))");
    }

    #[test]
    fn view_body_follows_as() {
        assert_eq!(
            view_body("CREATE VIEW v (a, b) AS SELECT 1 AS a, 2 AS b"),
            "SELECT 1 AS a, 2 AS b"
        );
    }
}
