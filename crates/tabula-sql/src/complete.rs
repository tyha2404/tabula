//! Context-aware code completion: tables after `FROM` / `JOIN`, columns of
//! the tables (and aliases) a statement uses, `alias.` and `schema.`
//! qualifiers, keywords and common functions.
//!
//! Works on half-typed SQL with only the metadata already cached; schemas
//! that are needed but not loaded yet are reported in
//! [`Completion::missing_schemas`] so the caller can fetch them.

use std::ops::Range;

use crate::Dialect;
use crate::lexer::{Lexer, Token, TokenKind};

/// Database objects known to the editor (a snapshot of the metadata cache).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Schema that unqualified names resolve to.
    pub default_schema: Option<String>,
    pub schemas: Vec<SchemaMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaMeta {
    pub name: String,
    /// `None` until the schema has been loaded.
    pub tables: Option<Vec<TableMeta>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableMeta {
    pub name: String,
    pub view: bool,
    pub columns: Vec<ColumnMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary_key: bool,
}

impl Catalog {
    pub fn schema(&self, name: &str) -> Option<&SchemaMeta> {
        self.schemas.iter().find(|s| s.name == name).or_else(|| {
            self.schemas
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(name))
        })
    }

    fn default(&self) -> Option<&SchemaMeta> {
        self.default_schema.as_deref().and_then(|n| self.schema(n))
    }

    /// [`Catalog::find_table`] with another default schema (e.g. the
    /// database a MySQL console switched to).
    pub fn find_table_in(
        &self,
        default_schema: Option<&str>,
        schema: Option<&str>,
        name: &str,
    ) -> Lookup<'_> {
        match (schema, default_schema) {
            (None, Some(default)) if self.schema(default).is_some() => {
                match self.find_table(Some(default), name) {
                    Lookup::Unknown => self.find_table_any(name),
                    found => found,
                }
            }
            _ => self.find_table(schema, name),
        }
    }

    fn find_table_any(&self, name: &str) -> Lookup<'_> {
        self.schemas
            .iter()
            .find_map(|s| {
                s.tables
                    .as_ref()?
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(name))
            })
            .map_or(Lookup::Unknown, Lookup::Found)
    }

    /// Find a table by (optional schema and) name. Unqualified names look in
    /// the default schema first, then in every loaded schema.
    pub fn find_table(&self, schema: Option<&str>, name: &str) -> Lookup<'_> {
        fn in_schema<'c>(s: &'c SchemaMeta, name: &str) -> Option<&'c TableMeta> {
            let tables = s.tables.as_ref()?;
            tables
                .iter()
                .find(|t| t.name == name)
                .or_else(|| tables.iter().find(|t| t.name.eq_ignore_ascii_case(name)))
        }
        match schema {
            Some(schema) => match self.schema(schema) {
                None => Lookup::Unknown,
                Some(s) if s.tables.is_none() => Lookup::NotLoaded(s.name.clone()),
                Some(s) => in_schema(s, name).map_or(Lookup::Unknown, Lookup::Found),
            },
            None => {
                if let Some(s) = self.default() {
                    if s.tables.is_none() {
                        return Lookup::NotLoaded(s.name.clone());
                    }
                    if let Some(t) = in_schema(s, name) {
                        return Lookup::Found(t);
                    }
                }
                self.schemas
                    .iter()
                    .find_map(|s| in_schema(s, name))
                    .map_or(Lookup::Unknown, Lookup::Found)
            }
        }
    }
}

pub enum Lookup<'a> {
    Found(&'a TableMeta),
    NotLoaded(String),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Column,
    Alias,
    Table,
    View,
    Schema,
    Function,
    Keyword,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    pub kind: ItemKind,
    /// Extra information (column type, owning table...).
    pub detail: String,
    /// Text that replaces [`Completion::replace`] (quoted when needed).
    pub insert: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completion {
    /// Byte range of the typed prefix that an item replaces.
    pub replace: Range<usize>,
    pub items: Vec<Item>,
    /// Schemas whose objects are needed but not cached yet.
    pub missing_schemas: Vec<String>,
}

/// At most this many items are returned.
const MAX_ITEMS: usize = 300;

/// Completions for the cursor at byte `offset` of `sql`.
pub fn complete(sql: &str, offset: usize, dialect: Dialect, catalog: &Catalog) -> Completion {
    complete_in(sql, offset, dialect, catalog, None)
}

/// [`complete`] with unqualified names resolved in `default_schema` instead
/// of the catalog's default.
pub fn complete_in(
    sql: &str,
    offset: usize,
    dialect: Dialect,
    catalog: &Catalog,
    default_schema: Option<&str>,
) -> Completion {
    let mut offset = offset.min(sql.len());
    while !sql.is_char_boundary(offset) {
        offset -= 1;
    }
    let tokens: Vec<Token> = Lexer::new(sql, dialect).collect();
    if in_literal_or_comment(sql, &tokens, offset) {
        return Completion {
            replace: offset..offset,
            ..Completion::default()
        };
    }

    let prefix_start = sql[..offset]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_char(c))
        .last()
        .map_or(offset, |(i, _)| i);
    let prefix = &sql[prefix_start..offset];
    // `LIMIT 10`, `$1`: numbers and parameters, not names.
    if prefix.starts_with(|c: char| c.is_ascii_digit() || c == '$') {
        return Completion {
            replace: prefix_start..offset,
            ..Completion::default()
        };
    }
    let (qualifier, context_end) = qualifier_before(sql, prefix_start);

    // Tokens of the statement around the cursor.
    let scope = scope_at(sql, offset, prefix_start, dialect);
    let words: Vec<&Token> = tokens
        .iter()
        .filter(|t| !t.is_trivia() && t.range.start >= scope.start && t.range.end <= scope.end)
        .collect();
    let refs = table_refs(sql, &words);
    let ctes = cte_names(sql, &words);
    let before: Vec<&Token> = words
        .iter()
        .copied()
        .filter(|t| t.range.end <= context_end)
        .collect();

    let mut out = Builder {
        dialect,
        catalog,
        default_schema: default_schema
            .filter(|d| catalog.schema(d).is_some())
            .or(catalog.default_schema.as_deref()),
        items: Vec::new(),
        missing: Vec::new(),
    };
    let context = if !qualifier.is_empty() {
        out.qualified(&qualifier, &refs, &ctes);
        Context::Qualified
    } else if expects_table(sql, &before) {
        out.tables_of_default();
        out.schemas();
        for cte in &ctes {
            out.push(
                cte.clone(),
                ItemKind::Alias,
                "common table expression".into(),
            );
        }
        Context::Table
    } else {
        for r in &refs {
            out.columns_of_ref(r);
        }
        for r in &refs {
            let label = r.alias.clone().unwrap_or_else(|| r.name.clone());
            let detail = match &r.alias {
                Some(_) => format!("alias of {}", r.name),
                None => "table".into(),
            };
            out.push(label, ItemKind::Alias, detail);
        }
        if refs.is_empty() {
            out.tables_of_default();
        }
        out.functions();
        out.keywords(prefix);
        Context::Column
    };

    let mut items = rank(out.items, prefix, context);
    items.truncate(MAX_ITEMS);
    let mut missing = out.missing;
    missing.sort();
    missing.dedup();
    Completion {
        replace: prefix_start..offset,
        items,
        missing_schemas: missing,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Qualified,
    Table,
    Column,
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn in_literal_or_comment(sql: &str, tokens: &[Token], offset: usize) -> bool {
    tokens.iter().any(|t| {
        let inside = t.range.start < offset && offset < t.range.end;
        let text = t.text(sql);
        match t.kind {
            TokenKind::String => {
                // An unterminated literal runs to the end of the text.
                inside
                    || (offset == t.range.end
                        && t.range.end == sql.len()
                        && (text.len() < 2 || !text.ends_with(&text[..1])))
            }
            TokenKind::Comment => {
                let line_comment = text.starts_with("--") || text.starts_with('#');
                inside || (offset == t.range.end && (line_comment || !text.ends_with("*/")))
            }
            _ => false,
        }
    })
}

/// Identifiers before a `.` that precedes the prefix (`schema.table.` →
/// `["schema", "table"]`), and where the qualifier starts.
fn qualifier_before(sql: &str, prefix_start: usize) -> (Vec<String>, usize) {
    let mut parts = Vec::new();
    let mut end = prefix_start;
    while parts.len() < 2 && sql[..end].ends_with('.') {
        let dot = end - 1;
        let head = &sql[..dot];
        let (name, start) = match head.chars().last() {
            Some(q @ ('"' | '`' | ']')) => {
                let open = if q == ']' { '[' } else { q };
                let Some(start) = head[..head.len() - 1].rfind(open) else {
                    break;
                };
                let inner = &head[start + 1..head.len() - 1];
                let doubled: String = [q, q].iter().collect();
                (inner.replace(&doubled, &q.to_string()), start)
            }
            _ => {
                let start = head
                    .char_indices()
                    .rev()
                    .take_while(|&(_, c)| is_ident_char(c))
                    .last()
                    .map_or(dot, |(i, _)| i);
                if start == dot {
                    break;
                }
                (head[start..].to_owned(), start)
            }
        };
        parts.insert(0, name);
        end = start;
    }
    (parts, end)
}

/// Byte range of the statement the cursor is in (empty after a `;`).
fn scope_at(sql: &str, offset: usize, prefix_start: usize, dialect: Dialect) -> Range<usize> {
    let statements = crate::split(sql, dialect);
    let Some(ix) = statements
        .iter()
        .rposition(|s| s.range.start <= prefix_start)
    else {
        return offset..offset;
    };
    let s = &statements[ix];
    if s.range.end < offset && sql[s.range.end..offset].contains(';') {
        return offset..offset;
    }
    let end = statements
        .get(ix + 1)
        .map_or(sql.len(), |next| next.range.start);
    s.range.start..end.max(offset)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableRef {
    schema: Option<String>,
    name: String,
    alias: Option<String>,
}

/// Words that end a table reference instead of naming an alias.
const CLAUSE_WORDS: &[&str] = &[
    "WHERE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "OUTER",
    "ON",
    "USING",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "WINDOW",
    "RETURNING",
    "SET",
    "VALUES",
    "SELECT",
    "FROM",
    "AS",
    "LATERAL",
    "FOR",
    "FETCH",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "AND",
    "OR",
    "NOT",
    "DEFAULT",
    "STRAIGHT_JOIN",
    "TABLESAMPLE",
    "QUALIFY",
    "INTO",
    "DO",
    "OVERRIDING",
    "LOCK",
    "PARTITION",
    "USE",
    "IGNORE",
    "FORCE",
];

fn is_clause_word(word: &str) -> bool {
    CLAUSE_WORDS.iter().any(|w| w.eq_ignore_ascii_case(word))
}

fn ident(sql: &str, t: &Token) -> Option<String> {
    match t.kind {
        TokenKind::Word => Some(t.text(sql).to_owned()),
        TokenKind::QuotedIdent => {
            let raw = t.text(sql);
            let q = raw.chars().next()?;
            let close = if q == '[' { ']' } else { q };
            let inner = raw
                .strip_prefix(q)?
                .strip_suffix(close)
                .unwrap_or(&raw[1..]);
            let doubled: String = [close, close].iter().collect();
            Some(inner.replace(&doubled, &close.to_string()))
        }
        _ => None,
    }
}

fn is_punct(sql: &str, t: Option<&&Token>, p: &str) -> bool {
    t.is_some_and(|t| t.kind == TokenKind::Punct && t.text(sql) == p)
}

/// Tables named after `FROM`, `JOIN`, `UPDATE` and `INTO`, with aliases.
fn table_refs(sql: &str, words: &[&Token]) -> Vec<TableRef> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let t = words[i];
        let starter = ["FROM", "JOIN", "UPDATE", "INTO"]
            .into_iter()
            .find(|k| t.is_word(sql, k));
        let Some(starter) = starter else {
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while let Some((parts, next)) = qualified_name(sql, words, j) {
            j = next;
            // `FROM generate_series(1, 3) g` names a function, not a table.
            if starter != "INTO" && is_punct(sql, words.get(j), "(") {
                break;
            }
            let mut alias = None;
            if words.get(j).is_some_and(|w| w.is_word(sql, "AS")) {
                j += 1;
            }
            if let Some(w) = words.get(j)
                && let Some(name) = ident(sql, w)
                && (w.kind == TokenKind::QuotedIdent || !is_clause_word(&name))
                && starter != "INTO"
            {
                alias = Some(name);
                j += 1;
            }
            let (schema, name) = match parts.as_slice() {
                [name] => (None, name.clone()),
                [.., schema, name] => (Some(schema.clone()), name.clone()),
                [] => break,
            };
            refs.push(TableRef {
                schema,
                name,
                alias,
            });
            if starter == "FROM" && is_punct(sql, words.get(j), ",") {
                j += 1;
                continue;
            }
            break;
        }
        i = j.max(i + 1);
    }
    refs
}

/// `a.b.c` starting at `words[i]`: the parts and the index after them.
fn qualified_name(sql: &str, words: &[&Token], mut i: usize) -> Option<(Vec<String>, usize)> {
    let mut parts = vec![ident(sql, words.get(i)?)?];
    if words[i].kind == TokenKind::Word && is_clause_word(&parts[0]) {
        return None;
    }
    i += 1;
    while is_punct(sql, words.get(i), ".") {
        match words.get(i + 1).and_then(|t| ident(sql, t)) {
            Some(part) => parts.push(part),
            None => break,
        }
        i += 2;
    }
    Some((parts, i))
}

/// Names defined by `WITH name AS (...)` / `WITH name (cols) AS (...)`.
fn cte_names(sql: &str, words: &[&Token]) -> Vec<String> {
    let mut names = Vec::new();
    if !words.first().is_some_and(|t| t.is_word(sql, "WITH")) {
        return names;
    }
    let mut depth = 0;
    let mut expect_name = true;
    for (i, t) in words.iter().enumerate().skip(1) {
        if t.kind == TokenKind::Punct {
            match t.text(sql) {
                "(" => depth += 1,
                ")" => depth -= 1,
                "," if depth == 0 => expect_name = true,
                _ => {}
            }
            continue;
        }
        if depth != 0 {
            continue;
        }
        if t.is_word(sql, "RECURSIVE") {
            continue;
        }
        if expect_name {
            if let Some(name) = ident(sql, t) {
                let next = words.get(i + 1);
                if next.is_some_and(|n| n.is_word(sql, "AS")) || is_punct(sql, next, "(") {
                    names.push(name);
                }
            }
            expect_name = false;
        } else if t.kind == TokenKind::Word && !t.is_word(sql, "AS") {
            // The main statement started.
            if !t.is_word(sql, "NOT") && !t.is_word(sql, "MATERIALIZED") {
                break;
            }
        }
    }
    names
}

/// Whether a table name is expected at the cursor.
fn expects_table(sql: &str, before: &[&Token]) -> bool {
    let Some(last) = before.last() else {
        return false;
    };
    const TABLE_STARTERS: [&str; 5] = ["FROM", "JOIN", "UPDATE", "INTO", "TABLE"];
    if TABLE_STARTERS.iter().any(|k| last.is_word(sql, k)) {
        return true;
    }
    if before.len() == 1
        && ["DESCRIBE", "DESC", "TRUNCATE"]
            .iter()
            .any(|k| last.is_word(sql, k))
    {
        return true;
    }
    // `FROM a, |`: walk back to the clause keyword at the same depth.
    if last.kind == TokenKind::Punct && last.text(sql) == "," {
        let mut depth = 0;
        for t in before.iter().rev().skip(1) {
            if t.kind == TokenKind::Punct {
                match t.text(sql) {
                    ")" => depth += 1,
                    "(" if depth == 0 => return false,
                    "(" => depth -= 1,
                    _ => {}
                }
                continue;
            }
            if depth == 0 && t.kind == TokenKind::Word {
                let w = t.text(sql).to_ascii_uppercase();
                if w == "FROM" {
                    return true;
                }
                if is_clause_word(&w) || w == "BY" {
                    return false;
                }
            }
        }
    }
    false
}

struct Builder<'a> {
    dialect: Dialect,
    catalog: &'a Catalog,
    default_schema: Option<&'a str>,
    items: Vec<Item>,
    missing: Vec<String>,
}

impl Builder<'_> {
    fn push(&mut self, label: String, kind: ItemKind, detail: String) {
        let insert = match kind {
            ItemKind::Keyword | ItemKind::Function => label.clone(),
            _ => quote_if_needed(&label, self.dialect),
        };
        self.items.push(Item {
            label,
            kind,
            detail,
            insert,
        });
    }

    fn table_items(&mut self, schema: &SchemaMeta) {
        let Some(tables) = &schema.tables else {
            self.missing.push(schema.name.clone());
            return;
        };
        for t in tables {
            let (kind, what) = if t.view {
                (ItemKind::View, "view")
            } else {
                (ItemKind::Table, "table")
            };
            self.items.push(Item {
                label: t.name.clone(),
                kind,
                detail: format!("{what} in {}", schema.name),
                insert: quote_if_needed(&t.name, self.dialect),
            });
        }
    }

    fn tables_of_default(&mut self) {
        if let Some(schema) = self.default_schema.and_then(|d| self.catalog.schema(d)) {
            self.table_items(schema);
        }
    }

    fn schemas(&mut self) {
        for s in &self.catalog.schemas {
            self.push(s.name.clone(), ItemKind::Schema, "schema".into());
        }
    }

    fn column_items(&mut self, table: &TableMeta, owner: &str) {
        for c in &table.columns {
            let mut detail = format!("{owner} · {}", c.type_name);
            if c.primary_key {
                detail.push_str(" · PK");
            }
            self.push(c.name.clone(), ItemKind::Column, detail);
        }
    }

    fn columns_of_ref(&mut self, r: &TableRef) {
        match self
            .catalog
            .find_table_in(self.default_schema, r.schema.as_deref(), &r.name)
        {
            Lookup::Found(t) => {
                let owner = r.alias.clone().unwrap_or_else(|| t.name.clone());
                self.column_items(t, &owner);
            }
            Lookup::NotLoaded(schema) => self.missing.push(schema),
            Lookup::Unknown => {}
        }
    }

    fn qualified(&mut self, qualifier: &[String], refs: &[TableRef], ctes: &[String]) {
        match qualifier {
            [q] => {
                // An explicit alias wins, then a schema (`FROM billing.|` is
                // also parsed as a table named `billing`), then a table name.
                let alias = refs.iter().find(|r| {
                    r.alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(q))
                });
                if let Some(r) = alias {
                    return self.columns_of_ref(r);
                }
                if ctes.iter().any(|c| c.eq_ignore_ascii_case(q)) {
                    return;
                }
                if let Some(schema) = self.catalog.schema(q) {
                    return self.table_items(schema);
                }
                let by_name = refs
                    .iter()
                    .find(|r| r.alias.is_none() && r.name.eq_ignore_ascii_case(q));
                if let Some(r) = by_name {
                    return self.columns_of_ref(r);
                }
                if let Lookup::Found(t) = self.catalog.find_table_in(self.default_schema, None, q) {
                    let owner = t.name.clone();
                    self.column_items(t, &owner);
                }
            }
            [schema, table] => match self.catalog.find_table(Some(schema), table) {
                Lookup::Found(t) => {
                    let owner = t.name.clone();
                    self.column_items(t, &owner);
                }
                Lookup::NotLoaded(s) => self.missing.push(s),
                Lookup::Unknown => {}
            },
            _ => {}
        }
    }

    fn functions(&mut self) {
        let extra: &[&str] = match self.dialect {
            Dialect::Postgres => PG_FUNCTIONS,
            Dialect::MySql => MYSQL_FUNCTIONS,
            Dialect::Sqlite => SQLITE_FUNCTIONS,
            Dialect::Generic => &[],
        };
        for f in COMMON_FUNCTIONS.iter().chain(extra) {
            self.items.push(Item {
                label: (*f).to_owned(),
                kind: ItemKind::Function,
                detail: "function".into(),
                insert: format!("{f}("),
            });
        }
    }

    fn keywords(&mut self, prefix: &str) {
        let lower = !prefix.is_empty() && !prefix.chars().any(|c| c.is_uppercase());
        let extra: &[&str] = match self.dialect {
            Dialect::Postgres => PG_KEYWORDS,
            Dialect::MySql => MYSQL_KEYWORDS,
            Dialect::Sqlite => SQLITE_KEYWORDS,
            Dialect::Generic => &[],
        };
        for k in KEYWORDS.iter().chain(extra) {
            let text = if lower {
                k.to_lowercase()
            } else {
                (*k).to_owned()
            };
            self.items.push(Item {
                label: text.clone(),
                kind: ItemKind::Keyword,
                detail: "keyword".into(),
                insert: text,
            });
        }
    }
}

/// Filter by the typed prefix and order the best matches first.
fn rank(items: Vec<Item>, prefix: &str, context: Context) -> Vec<Item> {
    let needle = prefix.to_lowercase();
    let kind_rank = |k: ItemKind| -> u8 {
        match (context, k) {
            (_, ItemKind::Column) => 0,
            (Context::Table, ItemKind::Table | ItemKind::View | ItemKind::Alias) => 0,
            (_, ItemKind::Alias) => 1,
            (_, ItemKind::Table | ItemKind::View) => 2,
            (Context::Table, ItemKind::Schema) => 1,
            (_, ItemKind::Function) => 3,
            (_, ItemKind::Keyword) => 4,
            (_, ItemKind::Schema) => 5,
        }
    };
    let mut scored: Vec<(u8, u8, Item)> = items
        .into_iter()
        .filter_map(|item| {
            let score = match_score(&item.label.to_lowercase(), &needle)?;
            Some((score, kind_rank(item.kind), item))
        })
        .collect();
    scored.sort_by(|a, b| {
        (a.0, a.1)
            .cmp(&(b.0, b.1))
            .then_with(|| a.2.label.len().cmp(&b.2.label.len()))
            .then_with(|| a.2.label.to_lowercase().cmp(&b.2.label.to_lowercase()))
    });
    // The same label can come from two tables: keep both only when their
    // details differ (e.g. `id` of `users` and of `orders`).
    let mut seen = std::collections::HashSet::new();
    scored
        .into_iter()
        .map(|(_, _, item)| item)
        .filter(|item| seen.insert((item.label.clone(), item.kind, item.detail.clone())))
        .collect()
}

/// 0: prefix match, 1: match after `_`, 2: in-order characters; `None`: no match.
/// 0: prefix match, 1: match at a word start (`at` → `created_at`,
/// `join` → `left join`), 2: in-order characters starting with the first
/// one (`uid` → `user_id`); `None`: no match.
fn match_score(label: &str, needle: &str) -> Option<u8> {
    if needle.is_empty() || label.starts_with(needle) {
        return Some(0);
    }
    if label
        .split(['_', ' '])
        .skip(1)
        .any(|part| part.starts_with(needle))
    {
        return Some(1);
    }
    // Loose matching only from the first character: `ax` must not match
    // `max` or `create index`.
    if label.chars().next() != needle.chars().next() {
        return None;
    }
    let mut chars = label.chars();
    needle.chars().all(|n| chars.any(|c| c == n)).then_some(2)
}

/// Quote an identifier when the dialect would not read it back as written.
pub fn quote_if_needed(name: &str, dialect: Dialect) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        // PostgreSQL folds unquoted names to lower case.
        && (dialect != Dialect::Postgres || !name.chars().any(|c| c.is_ascii_uppercase()))
        && !RESERVED.iter().any(|r| r.eq_ignore_ascii_case(name));
    if plain {
        return name.to_owned();
    }
    let q = if dialect == Dialect::MySql { '`' } else { '"' };
    let escaped = name.replace(q, &format!("{q}{q}"));
    format!("{q}{escaped}{q}")
}

/// Words that cannot be used as bare identifiers in common dialects.
const RESERVED: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CHECK",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RIGHT",
    "SELECT",
    "SET",
    "TABLE",
    "THEN",
    "TO",
    "TRUE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USER",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
];

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "EXISTS",
    "BETWEEN",
    "LIKE",
    "AS",
    "ON",
    "JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "INNER JOIN",
    "FULL JOIN",
    "CROSS JOIN",
    "USING",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "DISTINCT",
    "UNION",
    "UNION ALL",
    "INTERSECT",
    "EXCEPT",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "CREATE TABLE",
    "CREATE VIEW",
    "CREATE INDEX",
    "ALTER TABLE",
    "DROP TABLE",
    "TRUNCATE",
    "ADD COLUMN",
    "PRIMARY KEY",
    "FOREIGN KEY",
    "REFERENCES",
    "DEFAULT",
    "CONSTRAINT",
    "UNIQUE",
    "CHECK",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "WITH",
    "RECURSIVE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "ASC",
    "DESC",
    "NULLS FIRST",
    "NULLS LAST",
    "EXPLAIN",
    "CAST",
    "TRUE",
    "FALSE",
    "OVER",
    "PARTITION BY",
    "WINDOW",
    "IF EXISTS",
    "IF NOT EXISTS",
];
const PG_KEYWORDS: &[&str] = &[
    "ILIKE",
    "RETURNING",
    "ON CONFLICT",
    "DO NOTHING",
    "DO UPDATE SET",
    "LATERAL",
    "FILTER",
    "EXPLAIN ANALYZE",
    "CREATE SCHEMA",
    "CREATE SEQUENCE",
    "CREATE MATERIALIZED VIEW",
    "REFRESH MATERIALIZED VIEW",
    "SIMILAR TO",
    "IS DISTINCT FROM",
    "VACUUM",
    "ANALYZE",
];
const MYSQL_KEYWORDS: &[&str] = &[
    "SHOW DATABASES",
    "SHOW TABLES",
    "SHOW COLUMNS FROM",
    "SHOW CREATE TABLE",
    "DESCRIBE",
    "USE",
    "AUTO_INCREMENT",
    "ENGINE",
    "ON DUPLICATE KEY UPDATE",
    "REPLACE INTO",
    "STRAIGHT_JOIN",
];
const SQLITE_KEYWORDS: &[&str] = &[
    "PRAGMA",
    "AUTOINCREMENT",
    "WITHOUT ROWID",
    "RETURNING",
    "ON CONFLICT",
    "INSERT OR REPLACE",
    "INSERT OR IGNORE",
    "ATTACH DATABASE",
    "VACUUM",
];

const COMMON_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "coalesce",
    "nullif",
    "lower",
    "upper",
    "length",
    "trim",
    "substr",
    "replace",
    "round",
    "abs",
    "row_number",
    "rank",
    "dense_rank",
    "lag",
    "lead",
];
const PG_FUNCTIONS: &[&str] = &[
    "now",
    "current_date",
    "current_timestamp",
    "date_trunc",
    "extract",
    "to_char",
    "to_date",
    "to_timestamp",
    "age",
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "json_build_object",
    "jsonb_build_object",
    "jsonb_set",
    "generate_series",
    "concat",
    "split_part",
    "regexp_replace",
    "greatest",
    "least",
    "unnest",
    "substring",
    "position",
    "format",
    "md5",
    "gen_random_uuid",
];
const MYSQL_FUNCTIONS: &[&str] = &[
    "now",
    "curdate",
    "date_format",
    "date_add",
    "date_sub",
    "datediff",
    "concat",
    "concat_ws",
    "ifnull",
    "if",
    "group_concat",
    "json_extract",
    "json_object",
    "substring",
    "substring_index",
    "greatest",
    "least",
    "uuid",
    "unix_timestamp",
    "from_unixtime",
    "str_to_date",
];
const SQLITE_FUNCTIONS: &[&str] = &[
    "ifnull",
    "iif",
    "datetime",
    "date",
    "time",
    "strftime",
    "julianday",
    "group_concat",
    "json_extract",
    "json_object",
    "printf",
    "instr",
    "typeof",
    "random",
    "total",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let col = |name: &str, ty: &str, pk: bool| ColumnMeta {
            name: name.into(),
            type_name: ty.into(),
            nullable: !pk,
            primary_key: pk,
        };
        Catalog {
            default_schema: Some("public".into()),
            schemas: vec![
                SchemaMeta {
                    name: "public".into(),
                    tables: Some(vec![
                        TableMeta {
                            name: "users".into(),
                            view: false,
                            columns: vec![
                                col("id", "int4", true),
                                col("email", "text", false),
                                col("created_at", "timestamptz", false),
                            ],
                        },
                        TableMeta {
                            name: "orders".into(),
                            view: false,
                            columns: vec![
                                col("id", "int4", true),
                                col("user_id", "int4", false),
                                col("total", "numeric", false),
                            ],
                        },
                        TableMeta {
                            name: "Order Items".into(),
                            view: true,
                            columns: vec![col("sku", "text", false)],
                        },
                    ]),
                },
                SchemaMeta {
                    name: "audit".into(),
                    tables: None,
                },
                SchemaMeta {
                    name: "billing".into(),
                    tables: Some(vec![TableMeta {
                        name: "invoices".into(),
                        view: false,
                        columns: vec![col("number", "text", true)],
                    }]),
                },
            ],
        }
    }

    /// Complete at the `|` marker.
    fn at(sql_with_cursor: &str) -> Completion {
        let offset = sql_with_cursor.find('|').expect("cursor marker");
        let sql = sql_with_cursor.replace('|', "");
        complete(&sql, offset, Dialect::Postgres, &catalog())
    }

    fn labels(c: &Completion, kind: ItemKind) -> Vec<String> {
        c.items
            .iter()
            .filter(|i| i.kind == kind)
            .map(|i| i.label.clone())
            .collect()
    }

    #[test]
    fn tables_after_from_and_join() {
        let c = at("SELECT * FROM |");
        assert_eq!(labels(&c, ItemKind::Table), ["users", "orders"]);
        assert_eq!(labels(&c, ItemKind::View), ["Order Items"]);
        assert!(labels(&c, ItemKind::Schema).contains(&"billing".to_string()));
        assert!(labels(&c, ItemKind::Keyword).is_empty());

        let c = at("SELECT * FROM users u JOIN or|");
        assert_eq!(c.items[0].label, "orders");
        assert_eq!(c.replace, 27..29);
        // Second table of a FROM list.
        let c = at("select * from users, |");
        assert!(labels(&c, ItemKind::Table).contains(&"orders".to_string()));
        // Views with spaces and capitals are quoted on insert.
        let view = c.items.iter().find(|i| i.label == "Order Items").unwrap();
        assert_eq!(view.insert, "\"Order Items\"");
    }

    #[test]
    fn columns_of_tables_in_the_statement() {
        // The FROM clause comes after the cursor.
        let c = at("SELECT em| FROM users");
        assert_eq!(c.items[0].label, "email");
        assert_eq!(c.items[0].detail, "users · text");

        let c = at("SELECT | FROM users u JOIN orders o ON o.user_id = u.id");
        let cols = labels(&c, ItemKind::Column);
        assert!(cols.contains(&"email".to_string()) && cols.contains(&"total".to_string()));
        // `id` of both tables stays, with different details.
        assert_eq!(cols.iter().filter(|c| *c == "id").count(), 2);
        assert!(labels(&c, ItemKind::Alias).contains(&"o".to_string()));
        assert!(labels(&c, ItemKind::Keyword).contains(&"FROM".to_string()));
        // Columns rank before keywords and functions.
        assert_eq!(c.items[0].kind, ItemKind::Column);
    }

    #[test]
    fn alias_and_schema_qualifiers() {
        let c = at("SELECT o.| FROM orders AS o");
        assert_eq!(labels(&c, ItemKind::Column), ["id", "total", "user_id"]);
        assert!(labels(&c, ItemKind::Keyword).is_empty());

        let c = at("SELECT u.cr| FROM users u WHERE u.id = 1");
        assert_eq!(labels(&c, ItemKind::Column), ["created_at"]);
        assert_eq!(c.replace, 9..11);

        let c = at("SELECT * FROM billing.|");
        assert_eq!(labels(&c, ItemKind::Table), ["invoices"]);
        let c = at("SELECT billing.invoices.| FROM billing.invoices");
        assert_eq!(labels(&c, ItemKind::Column), ["number"]);
        // A table name without alias works as a qualifier too.
        let c = at("SELECT users.| FROM users");
        assert_eq!(labels(&c, ItemKind::Column).len(), 3);
        let c = at("SELECT \"Order Items\".| FROM \"Order Items\"");
        assert_eq!(labels(&c, ItemKind::Column), ["sku"]);
    }

    #[test]
    fn same_table_name_in_two_schemas() {
        // `billing.users` has other columns than `public.users`.
        let mut cat = catalog();
        let billing = cat
            .schemas
            .iter_mut()
            .find(|s| s.name == "billing")
            .unwrap();
        billing.tables.as_mut().unwrap().push(TableMeta {
            name: "users".into(),
            view: false,
            columns: vec![ColumnMeta {
                name: "account_no".into(),
                type_name: "text".into(),
                nullable: false,
                primary_key: true,
            }],
        });
        let at = |sql_with_cursor: &str| {
            let offset = sql_with_cursor.find('|').unwrap();
            complete(
                &sql_with_cursor.replace('|', ""),
                offset,
                Dialect::Postgres,
                &cat,
            )
        };
        assert_eq!(
            labels(&at("SELECT u.| FROM billing.users u"), ItemKind::Column),
            ["account_no"]
        );
        // Unqualified: the default schema wins.
        let cols = labels(&at("SELECT u.| FROM users u"), ItemKind::Column);
        assert!(cols.contains(&"email".to_string()) && !cols.contains(&"account_no".to_string()));
        // Both in one query keep their own columns.
        let c = at("SELECT | FROM users p JOIN billing.users b ON true");
        let cols = labels(&c, ItemKind::Column);
        assert!(cols.contains(&"email".to_string()) && cols.contains(&"account_no".to_string()));
        assert!(
            matches!(cat.find_table(Some("billing"), "users"), Lookup::Found(t) if t.columns[0].name == "account_no")
        );
    }

    #[test]
    fn reports_schemas_that_are_not_loaded() {
        let c = at("SELECT * FROM audit.|");
        assert!(c.items.is_empty());
        assert_eq!(c.missing_schemas, ["audit"]);
        let c = at("SELECT x.| FROM audit.log x");
        assert_eq!(c.missing_schemas, ["audit"]);
    }

    #[test]
    fn keywords_follow_the_typed_case_and_fuzzy_matching() {
        let c = at("sel|");
        assert_eq!(c.items[0].label, "select");
        let c = at("SEL|");
        assert_eq!(c.items[0].insert, "SELECT");
        // `uid` matches `user_id` (in-order characters), after better matches.
        let c = at("SELECT uid| FROM orders");
        assert!(labels(&c, ItemKind::Column).contains(&"user_id".to_string()));
        // `_at` style: a match after an underscore.
        let c = at("SELECT at| FROM users");
        assert_eq!(c.items[0].label, "created_at");
        // Loose matches start with the typed first letter: `ax` is not `max`
        // nor `create index`.
        let c = at("SELECT ax|");
        assert!(
            !c.items
                .iter()
                .any(|i| i.label == "max" || i.label.starts_with("create"))
        );
        let f = at("SELECT coal|").items[0].clone();
        assert_eq!(
            (f.label.as_str(), f.insert.as_str()),
            ("coalesce", "coalesce(")
        );
    }

    #[test]
    fn nothing_inside_strings_and_comments() {
        assert!(at("SELECT 'us|'").items.is_empty());
        assert!(at("SELECT 1 -- fr|").items.is_empty());
        assert!(at("SELECT /* fr| */ 1").items.is_empty());
        assert!(at("SELECT 'unterminated |").items.is_empty());
        assert!(!at("SELECT 'x' |").items.is_empty());
        assert!(at("SELECT * FROM users LIMIT 10|").items.is_empty());
    }

    #[test]
    fn statement_scope_and_ctes() {
        // Tables of the other statement do not leak in.
        let c = at("SELECT * FROM orders;\nSELECT | FROM users;");
        let cols = labels(&c, ItemKind::Column);
        assert!(cols.contains(&"email".to_string()) && !cols.contains(&"total".to_string()));
        // After a `;`, a new statement starts.
        let c = at("SELECT * FROM orders; |");
        assert!(labels(&c, ItemKind::Column).is_empty());

        let c = at("WITH recent AS (SELECT * FROM orders) SELECT * FROM |");
        assert!(labels(&c, ItemKind::Alias).contains(&"recent".to_string()));
        let c = at("WITH a AS (SELECT 1), b (x) AS (SELECT 2) SELECT * FROM |");
        assert_eq!(labels(&c, ItemKind::Alias), ["a", "b"]);
    }

    #[test]
    fn insert_update_and_function_sources() {
        let c = at("INSERT INTO orders (|");
        assert!(labels(&c, ItemKind::Column).contains(&"total".to_string()));
        let c = at("UPDATE users SET em|");
        assert_eq!(c.items[0].label, "email");
        let c = at("SELECT | FROM generate_series(1, 3) g");
        assert!(labels(&c, ItemKind::Column).is_empty());
    }

    #[test]
    fn another_default_schema() {
        let cat = catalog();
        let at_in = |q: &str, default: &str| {
            let offset = q.find('|').unwrap();
            complete_in(
                &q.replace('|', ""),
                offset,
                Dialect::MySql,
                &cat,
                Some(default),
            )
        };
        let c = at_in("SELECT * FROM |", "billing");
        assert_eq!(labels(&c, ItemKind::Table), ["invoices"]);
        let c = at_in("SELECT | FROM invoices", "billing");
        assert_eq!(labels(&c, ItemKind::Column), ["number"]);
        // An unknown override falls back to the catalog's default.
        let c = at_in("SELECT * FROM |", "nope");
        assert!(labels(&c, ItemKind::Table).contains(&"users".to_string()));
    }

    #[test]
    fn quoting_rules() {
        assert_eq!(quote_if_needed("users", Dialect::Postgres), "users");
        assert_eq!(quote_if_needed("Users", Dialect::Postgres), "\"Users\"");
        assert_eq!(quote_if_needed("Users", Dialect::MySql), "Users");
        assert_eq!(quote_if_needed("order", Dialect::MySql), "`order`");
        assert_eq!(quote_if_needed("a\"b", Dialect::Sqlite), "\"a\"\"b\"");
        assert_eq!(quote_if_needed("1st", Dialect::Generic), "\"1st\"");
    }
}
