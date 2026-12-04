//! Non-UI logic of the data tools: diff selection → migration script, data
//! sync scripts, CSV column mapping and type inference, transfer DDL.

use std::collections::{HashMap, HashSet};

use tabula_compare::{DataDiff, Difference, ObjectKind, SchemaChange, SchemaDiff};
use tabula_core::{Row, Value};
use tabula_export::{quote_ident, sql_literal};
use tabula_meta::{Column as MetaColumn, ConstraintKind, Table, generate_table_ddl, map_type};
use tabula_sql::Dialect;

// ----- schema compare ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Added,
    Removed,
    Changed,
}

impl ItemKind {
    pub fn label(self) -> &'static str {
        match self {
            ItemKind::Added => "Added",
            ItemKind::Removed => "Removed",
            ItemKind::Changed => "Changed",
        }
    }
}

/// One object of the diff tree (a table, view, sequence, routine or
/// trigger) and the changes that concern it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffItem {
    pub kind: ItemKind,
    pub object: ObjectKind,
    pub name: String,
    /// Why an object that does not differ is in the script.
    pub note: Option<String>,
    /// Indices into [`SchemaDiff::changes`], in script order.
    pub changes: Vec<usize>,
    /// Why applying this item may lose data (empty: safe).
    pub data_loss: Vec<String>,
}

/// SQL statements of a change, as generated.
pub fn change_sql(change: &SchemaChange) -> Vec<String> {
    change.statements()
}

/// Why `statement` may destroy data, if it may.
pub fn data_loss_reason(statement: &str) -> Option<String> {
    let upper = statement
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    let upper = upper.split_whitespace().collect::<Vec<_>>().join(" ");
    if upper.contains("DROP TABLE") {
        Some("drops a table and all its rows".into())
    } else if upper.contains("DROP COLUMN") {
        Some("drops a column and its values".into())
    } else if upper.contains(" TYPE ") && upper.contains("ALTER COLUMN") {
        Some("changes a column type (values may be converted or rejected)".into())
    } else if upper.contains("MODIFY COLUMN") {
        Some("redefines a column (values may be truncated)".into())
    } else if upper.contains("DROP SEQUENCE") {
        Some("drops a sequence and its current value".into())
    } else {
        None
    }
}

/// Group the changes per object: Added / Removed / Changed. Constraint
/// changes split off a new (or dropped) table stay with that table; the drop
/// and create of a changed view / routine / trigger form one item.
pub fn diff_items(diff: &SchemaDiff) -> Vec<DiffItem> {
    let added: HashSet<&str> = diff
        .changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::AddTable { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let removed: HashSet<&str> = diff
        .changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::DropTable { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut items: Vec<DiffItem> = Vec::new();
    let mut index: HashMap<(ObjectKind, ItemKind, String), usize> = HashMap::new();
    for (i, change) in diff.changes.iter().enumerate() {
        let (kind, name) = match change {
            SchemaChange::AddTable { name, .. } => (ItemKind::Added, name),
            SchemaChange::DropTable { name, .. } => (ItemKind::Removed, name),
            SchemaChange::AlterTable { name, .. } if added.contains(name.as_str()) => {
                (ItemKind::Added, name)
            }
            SchemaChange::AlterTable { name, .. } if removed.contains(name.as_str()) => {
                (ItemKind::Removed, name)
            }
            SchemaChange::AlterTable { name, .. } => (ItemKind::Changed, name),
            SchemaChange::Object {
                name, difference, ..
            } => (
                match difference {
                    Difference::Added => ItemKind::Added,
                    Difference::Removed => ItemKind::Removed,
                    Difference::Changed => ItemKind::Changed,
                },
                name,
            ),
        };
        let object = change.object_kind();
        let note = match change {
            SchemaChange::Object { note, .. } => note.clone(),
            _ => None,
        };
        let ix = *index
            .entry((object, kind, name.clone()))
            .or_insert_with(|| {
                items.push(DiffItem {
                    kind,
                    object,
                    name: name.clone(),
                    note,
                    changes: Vec::new(),
                    data_loss: Vec::new(),
                });
                items.len() - 1
            });
        items[ix].changes.push(i);
        for stmt in change_sql(change) {
            if let Some(reason) = data_loss_reason(&stmt)
                && !items[ix].data_loss.contains(&reason)
            {
                items[ix].data_loss.push(reason);
            }
        }
    }
    items
}

/// The migration script for the selected items (`selected[i]` for
/// `items[i]`), in the dependency order of [`tabula_compare::compare_schemas`].
/// Statements that may lose data are preceded by a `-- WARNING` line.
pub fn migration_script(
    diff: &SchemaDiff,
    items: &[DiffItem],
    selected: &[bool],
    header: &str,
) -> String {
    let mut chosen: Vec<(usize, ItemKind, ObjectKind)> = items
        .iter()
        .zip(selected)
        .filter(|(_, s)| **s)
        .flat_map(|(item, _)| {
            item.changes
                .iter()
                .map(move |&c| (c, item.kind, item.object))
        })
        .collect();
    chosen.sort_unstable_by_key(|(c, _, _)| *c);
    let mut out = String::new();
    for line in header.lines() {
        out.push_str("-- ");
        out.push_str(line);
        out.push('\n');
    }
    if items.is_empty() {
        out.push_str("-- No differences.\n");
        return out;
    }
    if chosen.is_empty() {
        out.push_str("-- Nothing selected.\n");
        return out;
    }
    for (c, kind, object) in chosen {
        let change = &diff.changes[c];
        let name = change.name();
        out.push_str(&format!(
            "\n-- [{}] {} {name}\n",
            kind.label(),
            object.label()
        ));
        for stmt in change_sql(change) {
            if let Some(reason) = data_loss_reason(&stmt) {
                out.push_str(&format!("-- WARNING: data loss: {reason}\n"));
            }
            let stmt = stmt.trim_end();
            out.push_str(stmt);
            if !stmt.ends_with(';')
                && !stmt
                    .lines()
                    .last()
                    .is_some_and(|l| l.trim_start().starts_with("--"))
            {
                out.push(';');
            }
            out.push('\n');
        }
    }
    out
}

/// Lines of `left` missing from `right` (by text), for side-by-side colouring.
pub fn changed_lines(left: &str, right: &str) -> Vec<bool> {
    let other: HashSet<&str> = right.lines().map(str::trim).collect();
    left.lines().map(|l| !other.contains(l.trim())).collect()
}

// ----- data compare ---------------------------------------------------------

fn where_clause(dialect: Dialect, columns: &[String], key_cols: &[usize], row: &Row) -> String {
    let all: Vec<usize>;
    let keys = if key_cols.is_empty() {
        all = (0..columns.len()).collect();
        &all
    } else {
        key_cols
    };
    keys.iter()
        .map(|&i| {
            let col = quote_ident(&columns[i], dialect);
            match row.get(i) {
                None | Some(Value::Null) => format!("{col} IS NULL"),
                Some(v) => format!("{col} = {}", sql_literal(v, dialect)),
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Cells of `a` that differ from `b`.
pub fn changed_cells(a: &Row, b: &Row) -> Vec<bool> {
    (0..a.len().max(b.len()))
        .map(|i| match (a.get(i), b.get(i)) {
            (Some(Value::Float(x)), Some(Value::Float(y))) => {
                !(x == y || (x.is_nan() && y.is_nan()))
            }
            (x, y) => x != y,
        })
        .collect()
}

/// Statements making the target table equal to the source: `DELETE` rows
/// only in the target, `UPDATE` changed columns, `INSERT` rows only in the
/// source. Duplicate keys are listed as comments and left alone.
pub fn sync_script(
    dialect: Dialect,
    table: &str,
    columns: &[String],
    key_cols: &[usize],
    diff: &DataDiff,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "-- Sync {table}: {} delete(s), {} update(s), {} insert(s)\n",
        diff.only_in_target.len(),
        diff.different.len(),
        diff.only_in_source.len()
    ));
    for dup in &diff.duplicates {
        let key: Vec<String> = dup.key.iter().map(|v| v.display().into_owned()).collect();
        out.push_str(&format!(
            "-- skipped duplicate key ({}): {} source / {} target row(s)\n",
            key.join(", "),
            dup.source_rows.len(),
            dup.target_rows.len()
        ));
    }
    for row in &diff.only_in_target {
        out.push_str(&format!(
            "DELETE FROM {table} WHERE {};\n",
            where_clause(dialect, columns, key_cols, row)
        ));
    }
    for (src, tgt) in &diff.different {
        let sets: Vec<String> = changed_cells(src, tgt)
            .iter()
            .enumerate()
            .filter(|(i, changed)| **changed && !key_cols.contains(i) && *i < columns.len())
            .map(|(i, _)| {
                format!(
                    "{} = {}",
                    quote_ident(&columns[i], dialect),
                    sql_literal(src.get(i).unwrap_or(&Value::Null), dialect)
                )
            })
            .collect();
        if sets.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "UPDATE {table} SET {} WHERE {};\n",
            sets.join(", "),
            where_clause(dialect, columns, key_cols, tgt)
        ));
    }
    let list: Vec<String> = columns.iter().map(|c| quote_ident(c, dialect)).collect();
    for row in &diff.only_in_source {
        let values: Vec<String> = row.iter().map(|v| sql_literal(v, dialect)).collect();
        out.push_str(&format!(
            "INSERT INTO {table} ({}) VALUES ({});\n",
            list.join(", "),
            values.join(", ")
        ));
    }
    out
}

/// Parse a comma separated list of key column names into indices of
/// `columns` (case-insensitive). Unknown names are an error.
pub fn parse_key_columns(text: &str, columns: &[String]) -> Result<Vec<usize>, String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| {
            columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("unknown key column `{name}`"))
        })
        .collect()
}

// ----- import -----------------------------------------------------------------

fn normalize(name: &str) -> String {
    name.trim_start_matches('\u{feff}')
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '-' { '_' } else { c })
        .collect()
}

/// For each file column, the table column it goes to (matched by name:
/// exactly first, then case-, space- and dash-insensitively). A table
/// column is used at most once.
pub fn auto_map(file: &[String], table: &[String]) -> Vec<Option<usize>> {
    let mut used = vec![false; table.len()];
    let mut out = vec![None; file.len()];
    for (fi, f) in file.iter().enumerate() {
        if let Some(ti) = table.iter().position(|t| t == f)
            && !used[ti]
        {
            used[ti] = true;
            out[fi] = Some(ti);
        }
    }
    for (fi, f) in file.iter().enumerate() {
        if out[fi].is_some() {
            continue;
        }
        let nf = normalize(f);
        if let Some(ti) = (0..table.len()).find(|&ti| !used[ti] && normalize(&table[ti]) == nf) {
            used[ti] = true;
            out[fi] = Some(ti);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Inferred {
    Boolean,
    Integer,
    BigInt,
    Double,
    Date,
    Timestamp,
    Text,
}

impl Inferred {
    pub fn sql_type(self, dialect: Dialect) -> &'static str {
        match dialect {
            Dialect::Postgres | Dialect::Generic => match self {
                Inferred::Boolean => "boolean",
                Inferred::Integer => "integer",
                Inferred::BigInt => "bigint",
                Inferred::Double => "double precision",
                Inferred::Date => "date",
                Inferred::Timestamp => "timestamp",
                Inferred::Text => "text",
            },
            Dialect::MySql => match self {
                Inferred::Boolean => "TINYINT(1)",
                Inferred::Integer => "INT",
                Inferred::BigInt => "BIGINT",
                Inferred::Double => "DOUBLE",
                Inferred::Date => "DATE",
                Inferred::Timestamp => "DATETIME",
                Inferred::Text => "TEXT",
            },
            Dialect::Sqlite => match self {
                Inferred::Boolean | Inferred::Integer | Inferred::BigInt => "INTEGER",
                Inferred::Double => "REAL",
                _ => "TEXT",
            },
        }
    }
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
        && (1..=12).contains(&s[5..7].parse::<u32>().unwrap_or(0))
        && (1..=31).contains(&s[8..10].parse::<u32>().unwrap_or(0))
}

fn is_timestamp(s: &str) -> bool {
    if s.len() < 19 || !is_date(&s[..10]) {
        return false;
    }
    let sep = s.as_bytes()[10];
    let time = &s[11..];
    let t = time.as_bytes();
    (sep == b' ' || sep == b'T')
        && t.len() >= 8
        && t[2] == b':'
        && t[5] == b':'
        && t[..8]
            .iter()
            .enumerate()
            .all(|(i, c)| i == 2 || i == 5 || c.is_ascii_digit())
        && time[8..]
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | ':' | 'Z'))
}

fn infer_one(s: &str) -> Inferred {
    let t = s.trim();
    if t.is_empty() || t != s {
        return Inferred::Text;
    }
    if matches!(t.to_ascii_lowercase().as_str(), "true" | "false") {
        return Inferred::Boolean;
    }
    let digits = t.strip_prefix('-').unwrap_or(t);
    let leading_zero = digits.len() > 1 && digits.starts_with('0');
    if !leading_zero && digits.bytes().all(|b| b.is_ascii_digit()) && !digits.is_empty() {
        return match t.parse::<i64>() {
            Ok(n) if i32::try_from(n).is_ok() => Inferred::Integer,
            Ok(_) => Inferred::BigInt,
            Err(_) => Inferred::Text,
        };
    }
    if !leading_zero
        && t.contains(['.', 'e', 'E'])
        && t.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'-' | b'+'))
        && t.parse::<f64>().is_ok_and(f64::is_finite)
    {
        return Inferred::Double;
    }
    if is_date(t) {
        return Inferred::Date;
    }
    if is_timestamp(t) {
        return Inferred::Timestamp;
    }
    Inferred::Text
}

fn widen(a: Inferred, b: Inferred) -> Inferred {
    use Inferred::*;
    match (a, b) {
        _ if a == b => a,
        (Integer | BigInt | Double, Integer | BigInt | Double) => a.max(b),
        (Date | Timestamp, Date | Timestamp) => Timestamp,
        _ => Text,
    }
}

/// Inferred type and nullability of each of `width` columns from sample rows
/// of text values (a column with no values at all is nullable text).
pub fn infer_types(rows: &[Row], width: usize) -> Vec<(Inferred, bool)> {
    (0..width)
        .map(|c| {
            let mut ty: Option<Inferred> = None;
            let mut nullable = false;
            for row in rows {
                match row.get(c) {
                    None | Some(Value::Null) => nullable = true,
                    Some(v) => {
                        let one = infer_one(&v.display());
                        ty = Some(ty.map_or(one, |t| widen(t, one)));
                    }
                }
            }
            (ty.unwrap_or(Inferred::Text), nullable || ty.is_none())
        })
        .collect()
}

/// `CREATE TABLE` for a new table holding a file's columns.
pub fn create_table_sql(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    types: &[(Inferred, bool)],
) -> String {
    let table = Table {
        name: table.to_owned(),
        columns: columns
            .iter()
            .zip(types)
            .map(|(name, (ty, _))| MetaColumn {
                name: normalize_name(name),
                type_name: ty.sql_type(dialect).to_owned(),
                // Only a sample was seen: later rows may hold NULLs.
                nullable: true,
                default: None,
                primary_key: false,
                auto_increment: false,
                comment: None,
            })
            .collect(),
        indexes: Vec::new(),
        constraints: Vec::new(),
        comment: None,
    };
    generate_table_ddl(dialect, schema, &table)
}

/// A file header as a column name (BOM and surrounding spaces removed).
pub fn normalize_name(name: &str) -> String {
    name.trim_start_matches('\u{feff}').trim().to_owned()
}

/// Split one line of a tab separated file (no quoting; `\N` and empty
/// fields are NULL).
pub fn split_tsv(line: &str) -> Row {
    line.trim_end_matches(['\r', '\n'])
        .split('\t')
        .map(|f| {
            if f.is_empty() || f == "\\N" {
                Value::Null
            } else {
                Value::Text(f.to_owned())
            }
        })
        .collect()
}

// ----- transfer ---------------------------------------------------------------

/// [`map_type`] after normalizing PostgreSQL's verbose type names, keeping
/// the length of `varchar(n)` and the precision of `numeric(p, s)`.
pub fn map_column_type(from: Dialect, to: Dialect, type_name: &str) -> String {
    if from == to {
        return type_name.to_owned();
    }
    let mut lower = type_name.trim().to_ascii_lowercase();
    // MySQL attributes: `int(11) unsigned zerofill`.
    let unsigned = lower.contains(" unsigned");
    for attr in [" zerofill", " unsigned", " signed"] {
        lower = lower.replace(attr, "");
    }
    let (base, args) = match lower.find('(') {
        Some(i) => (lower[..i].trim().to_owned(), Some(lower[i..].to_owned())),
        None => (lower.clone(), None),
    };
    if from == Dialect::MySql {
        // Integer display widths mean nothing elsewhere; unsigned values
        // need the next wider type.
        let wide = |t: &str| -> Option<String> {
            Some(match (to, t) {
                (Dialect::Postgres, "tinyint" | "smallint") if unsigned => if t == "tinyint" {
                    "smallint"
                } else {
                    "integer"
                }
                .to_owned(),
                (Dialect::Postgres, "mediumint" | "int" | "integer") if unsigned => {
                    "bigint".to_owned()
                }
                (Dialect::Postgres, "bigint") if unsigned => "numeric(20,0)".to_owned(),
                (Dialect::Postgres, "year") => "smallint".to_owned(),
                _ => return None,
            })
        };
        if let Some(t) = wide(&base) {
            return t;
        }
        if matches!(
            base.as_str(),
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint"
        ) {
            return map_type(from, to, &base);
        }
    }
    let base = match base.as_str() {
        "timestamp without time zone" => "timestamp".to_owned(),
        "timestamp with time zone" => "timestamptz".to_owned(),
        "time without time zone" | "time with time zone" => "time".to_owned(),
        "character varying" => "varchar".to_owned(),
        "character" => "char".to_owned(),
        _ => base,
    };
    let args = args.filter(|a| a.chars().all(|c| c.is_ascii_digit() || " (),".contains(c)));
    match (to, base.as_str(), &args) {
        (Dialect::MySql, "varchar", Some(a)) => format!("VARCHAR{a}"),
        (Dialect::MySql, "numeric" | "decimal", Some(a)) => format!("DECIMAL{a}"),
        (Dialect::Postgres, "varchar", Some(a)) => format!("varchar{a}"),
        (Dialect::Postgres, "char", Some(a)) => format!("char{a}"),
        (Dialect::MySql, "char", Some(a)) => format!("CHAR{a}"),
        (Dialect::Postgres, "numeric" | "decimal", Some(a)) => format!("numeric{a}"),
        (Dialect::Postgres, "timestamptz", _) => "timestamptz".to_owned(),
        _ => map_type(from, to, &base),
    }
}

/// The definition of `source` re-created for another dialect: types mapped
/// with [`map_type`], foreign keys left out (their tables may not exist
/// there), and defaults and checks kept only within the same dialect.
pub fn transfer_table(source: &Table, from: Dialect, to: Dialect, name: &str) -> Table {
    let same = from == to;
    Table {
        name: name.to_owned(),
        columns: source
            .columns
            .iter()
            .map(|c| MetaColumn {
                type_name: match map_column_type(from, to, &c.type_name) {
                    // An identity column must be an integer type (an
                    // unsigned BIGINT maps to numeric otherwise).
                    t if c.auto_increment
                        && to == Dialect::Postgres
                        && t.starts_with("numeric") =>
                    {
                        "bigint".to_owned()
                    }
                    t => t,
                },
                default: c
                    .default
                    .clone()
                    .filter(|d| same && !d.to_ascii_lowercase().contains("nextval(")),
                ..c.clone()
            })
            .collect(),
        indexes: source.indexes.clone(),
        constraints: source
            .constraints
            .iter()
            .filter(|c| match c.kind {
                ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } => true,
                ConstraintKind::Check { .. } => same,
                ConstraintKind::ForeignKey { .. } => false,
            })
            .cloned()
            .collect(),
        comment: source.comment.clone(),
    }
}

/// Tables a table references through its foreign keys (same schema only;
/// self-references left out).
fn references(table: &Table) -> Vec<&str> {
    table
        .constraints
        .iter()
        .filter_map(|c| match &c.kind {
            ConstraintKind::ForeignKey {
                ref_table,
                ref_schema: None,
                ..
            } if *ref_table != table.name => Some(ref_table.as_str()),
            _ => None,
        })
        .collect()
}

/// Indices of `tables` in foreign-key dependency order (referenced tables
/// first), grouped in levels whose tables only depend on earlier levels (so
/// one level can be copied in parallel). Tables in a cycle come last, in one
/// level, in name order.
pub fn dependency_levels(tables: &[Table]) -> Vec<Vec<usize>> {
    let index: HashMap<&str, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.as_str(), i))
        .collect();
    let deps: Vec<HashSet<usize>> = tables
        .iter()
        .map(|t| {
            references(t)
                .into_iter()
                .filter_map(|r| index.get(r).copied())
                .collect()
        })
        .collect();
    let mut done = vec![false; tables.len()];
    let mut levels = Vec::new();
    loop {
        let mut level: Vec<usize> = (0..tables.len())
            .filter(|&i| !done[i] && deps[i].iter().all(|&d| done[d]))
            .collect();
        if level.is_empty() {
            break;
        }
        level.sort_by(|&a, &b| tables[a].name.cmp(&tables[b].name));
        for &i in &level {
            done[i] = true;
        }
        levels.push(level);
    }
    let mut rest: Vec<usize> = (0..tables.len()).filter(|&i| !done[i]).collect();
    if !rest.is_empty() {
        rest.sort_by(|&a, &b| tables[a].name.cmp(&tables[b].name));
        levels.push(rest);
    }
    levels
}

/// `ALTER TABLE … ADD CONSTRAINT … FOREIGN KEY` statements re-creating the
/// foreign keys of `source` on the target table `name` in `schema`, for the
/// referenced tables in `available` (others are reported in the second list).
pub fn foreign_key_statements(
    source: &Table,
    to: Dialect,
    schema: &str,
    name: &str,
    available: &HashSet<String>,
) -> (Vec<String>, Vec<String>) {
    let (mut sql, mut skipped) = (Vec::new(), Vec::new());
    for c in &source.constraints {
        let ConstraintKind::ForeignKey {
            ref_table,
            ref_schema,
            ..
        } = &c.kind
        else {
            continue;
        };
        if ref_schema.is_some() || !available.contains(ref_table) {
            skipped.push(format!("{name}.{} → {ref_table}", c.name));
            continue;
        }
        sql.push(tabula_meta::generate_add_constraint_ddl(
            to,
            Some(schema),
            name,
            c,
        ));
    }
    (sql, skipped)
}

/// Make constraint and index names of tables re-created together valid on
/// the target: primary keys lose their name across dialects (MySQL calls
/// them all `PRIMARY`; the target picks its default), and unique
/// constraints / indexes get names unique across `tables` (PostgreSQL
/// index names are per schema, MySQL and SQLite ones per table) — a
/// clashing name gets the table name in front.
pub fn prepare_names(tables: &mut [Table], from: Dialect, to: Dialect) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut unique = |table: &str, name: &mut String| {
        if name.is_empty() {
            return;
        }
        if !seen.insert(name.clone()) {
            let mut candidate = format!("{table}_{name}");
            let mut n = 2;
            while seen.contains(&candidate) {
                candidate = format!("{table}_{name}_{n}");
                n += 1;
            }
            seen.insert(candidate.clone());
            *name = candidate;
        }
    };
    for t in tables.iter_mut() {
        let table = t.name.clone();
        for c in &mut t.constraints {
            match c.kind {
                ConstraintKind::PrimaryKey { .. } if from != to || c.name == "PRIMARY" => {
                    c.name.clear()
                }
                ConstraintKind::Unique { .. } => unique(&table, &mut c.name),
                _ => {}
            }
        }
        for idx in &mut t.indexes {
            unique(&table, &mut idx.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_compare::{DuplicateKey, compare_schemas};
    use tabula_meta::{Constraint, SchemaObjects};

    fn col(name: &str, ty: &str, pk: bool) -> MetaColumn {
        MetaColumn {
            name: name.into(),
            type_name: ty.into(),
            nullable: !pk,
            default: None,
            primary_key: pk,
            auto_increment: false,
            comment: None,
        }
    }

    fn table(name: &str, columns: Vec<MetaColumn>, constraints: Vec<Constraint>) -> Table {
        Table {
            name: name.into(),
            columns,
            indexes: vec![],
            constraints,
            comment: None,
        }
    }

    fn pk(name: &str) -> Constraint {
        Constraint {
            name: format!("{name}_pkey"),
            kind: ConstraintKind::PrimaryKey {
                columns: vec!["id".into()],
            },
        }
    }

    fn schemas() -> (SchemaObjects, SchemaObjects) {
        let parent = table(
            "parent",
            vec![col("id", "integer", true)],
            vec![pk("parent")],
        );
        let child = table(
            "child",
            vec![
                col("id", "integer", true),
                col("parent_id", "integer", false),
            ],
            vec![
                pk("child"),
                Constraint {
                    name: "child_parent_fk".into(),
                    kind: ConstraintKind::ForeignKey {
                        columns: vec!["parent_id".into()],
                        ref_schema: None,
                        ref_table: "parent".into(),
                        ref_columns: vec!["id".into()],
                    },
                },
            ],
        );
        let src = SchemaObjects {
            schema: "a".into(),
            tables: vec![
                child,
                parent,
                table(
                    "same",
                    vec![col("id", "integer", true), col("note", "text", false)],
                    vec![pk("same")],
                ),
            ],
            ..Default::default()
        };
        let tgt = SchemaObjects {
            schema: "b".into(),
            tables: vec![
                table(
                    "same",
                    vec![col("id", "integer", true), col("old", "text", false)],
                    vec![pk("same")],
                ),
                table("gone", vec![col("id", "integer", true)], vec![pk("gone")]),
            ],
            ..Default::default()
        };
        (src, tgt)
    }

    #[test]
    fn groups_changes_and_flags_data_loss() {
        let (src, tgt) = schemas();
        let diff = compare_schemas(Dialect::Postgres, Some("b"), &src, &tgt);
        let items = diff_items(&diff);
        let kinds: Vec<(ItemKind, &str)> =
            items.iter().map(|i| (i.kind, i.name.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (ItemKind::Added, "parent"),
                (ItemKind::Added, "child"),
                (ItemKind::Changed, "same"),
                (ItemKind::Removed, "gone"),
            ]
        );
        assert!(items[0].data_loss.is_empty());
        assert!(!items[2].data_loss.is_empty(), "drop column `old`");
        assert!(!items[3].data_loss.is_empty(), "drop table");
    }

    #[test]
    fn selection_keeps_dependency_order_and_warns() {
        let (src, tgt) = schemas();
        let diff = compare_schemas(Dialect::Postgres, Some("b"), &src, &tgt);
        let items = diff_items(&diff);
        let script = migration_script(&diff, &items, &[true, true, false, true], "head");
        assert!(script.starts_with("-- head\n"));
        let parent = script.find("CREATE TABLE \"b\".\"parent\"").unwrap();
        let child = script.find("CREATE TABLE \"b\".\"child\"").unwrap();
        assert!(parent < child, "parents first:\n{script}");
        assert!(!script.contains("\"old\""), "unselected change left out");
        let warn = script.find("-- WARNING: data loss: drops a table").unwrap();
        let drop = script.find("DROP TABLE \"b\".\"gone\"").unwrap();
        assert!(warn < drop);

        let none = migration_script(&diff, &items, &[false; 4], "x");
        assert!(none.contains("Nothing selected"));
    }

    #[test]
    fn data_loss_detection() {
        assert!(data_loss_reason("ALTER TABLE t DROP COLUMN c;").is_some());
        assert!(data_loss_reason("ALTER TABLE t ALTER COLUMN c TYPE int USING c::int;").is_some());
        assert!(data_loss_reason("ALTER TABLE t ADD COLUMN c int;").is_none());
        assert!(data_loss_reason("-- DROP TABLE x\nALTER TABLE t ADD COLUMN c int;").is_none());
    }

    #[test]
    fn sync_script_for_each_bucket() {
        let columns = vec!["id".to_string(), "name".to_string(), "qty".to_string()];
        let diff = DataDiff {
            only_in_source: vec![vec![
                Value::Int(3),
                Value::Text("O'Neil".into()),
                Value::Null,
            ]],
            only_in_target: vec![vec![Value::Int(4), Value::Text("x".into()), Value::Int(1)]],
            different: vec![(
                vec![Value::Int(2), Value::Text("new".into()), Value::Int(5)],
                vec![Value::Int(2), Value::Text("old".into()), Value::Int(5)],
            )],
            equal_count: 1,
            duplicates: vec![DuplicateKey {
                key: vec![Value::Int(9)],
                source_rows: vec![vec![], vec![]],
                target_rows: vec![],
            }],
        };
        let pg = sync_script(Dialect::Postgres, "\"s\".\"t\"", &columns, &[0], &diff);
        assert!(
            pg.contains("DELETE FROM \"s\".\"t\" WHERE \"id\" = 4;"),
            "{pg}"
        );
        assert!(
            pg.contains("UPDATE \"s\".\"t\" SET \"name\" = 'new' WHERE \"id\" = 2;"),
            "{pg}"
        );
        assert!(pg.contains(
            "INSERT INTO \"s\".\"t\" (\"id\", \"name\", \"qty\") VALUES (3, 'O''Neil', NULL);"
        ));
        assert!(pg.contains("-- skipped duplicate key (9)"));
        let del = pg.find("DELETE").unwrap();
        let ins = pg.find("INSERT").unwrap();
        assert!(del < ins);

        let my = sync_script(Dialect::MySql, "`t`", &columns, &[], &diff);
        assert!(my.contains("DELETE FROM `t` WHERE `id` = 4 AND `name` = 'x' AND `qty` = 1;"));
        assert!(my.contains("`qty` IS NULL") || !my.contains("WHERE `qty` = NULL"));
    }

    #[test]
    fn key_columns_parse() {
        let cols = vec!["Id".to_string(), "code".to_string()];
        assert_eq!(parse_key_columns("id, CODE", &cols).unwrap(), vec![0, 1]);
        assert_eq!(parse_key_columns("  ", &cols).unwrap(), Vec::<usize>::new());
        assert!(parse_key_columns("nope", &cols).is_err());
    }

    #[test]
    fn maps_columns_by_name() {
        let file: Vec<String> = ["\u{feff}ID", "Full Name", "email", "extra"]
            .map(String::from)
            .into();
        let table: Vec<String> = ["id", "full_name", "email"].map(String::from).into();
        assert_eq!(
            auto_map(&file, &table),
            vec![Some(0), Some(1), Some(2), None]
        );
        // exact match wins over a normalized one
        let file: Vec<String> = ["a b", "a_b"].map(String::from).into();
        let table: Vec<String> = ["a_b"].map(String::from).into();
        assert_eq!(auto_map(&file, &table), vec![None, Some(0)]);
    }

    #[test]
    fn infers_types() {
        let t = |s: &str| Value::Text(s.into());
        let rows = vec![
            vec![
                t("1"),
                t("1.5"),
                t("2026-01-02"),
                t("true"),
                t("007"),
                Value::Null,
                t("x"),
            ],
            vec![
                t("3000000000"),
                t("2"),
                t("2026-01-02 10:00:00"),
                t("FALSE"),
                t("8"),
                Value::Null,
                t("1"),
            ],
        ];
        let types = infer_types(&rows, 7);
        assert_eq!(types[0], (Inferred::BigInt, false));
        assert_eq!(types[1], (Inferred::Double, false));
        assert_eq!(types[2], (Inferred::Timestamp, false));
        assert_eq!(types[3], (Inferred::Boolean, false));
        assert_eq!(types[4].0, Inferred::Text, "leading zero keeps text");
        assert_eq!(types[5], (Inferred::Text, true));
        assert_eq!(types[6].0, Inferred::Text);
        assert_eq!(infer_types(&[vec![t("")]], 1)[0].0, Inferred::Text);

        let ddl = create_table_sql(
            Dialect::Postgres,
            Some("public"),
            "people",
            &["\u{feff}id".into(), "score".into()],
            &[(Inferred::Integer, false), (Inferred::Double, true)],
        );
        assert!(ddl.contains("CREATE TABLE \"public\".\"people\""), "{ddl}");
        assert!(ddl.contains("\"id\" integer,"), "{ddl}");
        assert!(ddl.contains("\"score\" double precision"), "{ddl}");
    }

    #[test]
    fn tsv_lines() {
        assert_eq!(
            split_tsv("a\t\t\\N\tb\r\n"),
            vec![
                Value::Text("a".into()),
                Value::Null,
                Value::Null,
                Value::Text("b".into())
            ]
        );
    }

    #[test]
    fn transfer_table_maps_types_and_drops_fks() {
        let mut t = table(
            "child",
            vec![col("id", "integer", true), col("flag", "boolean", false)],
            vec![
                pk("child"),
                Constraint {
                    name: "fk".into(),
                    kind: ConstraintKind::ForeignKey {
                        columns: vec!["id".into()],
                        ref_schema: None,
                        ref_table: "p".into(),
                        ref_columns: vec!["id".into()],
                    },
                },
            ],
        );
        t.columns[0].default = Some("nextval('child_id_seq'::regclass)".into());
        let out = transfer_table(&t, Dialect::Postgres, Dialect::MySql, "copy");
        assert_eq!(out.name, "copy");
        assert_eq!(out.columns[1].type_name, "TINYINT(1)");
        assert_eq!(out.columns[0].default, None);
        assert_eq!(out.constraints.len(), 1);
        let m = |t: &str| map_column_type(Dialect::Postgres, Dialect::MySql, t);
        assert_eq!(m("timestamp without time zone"), "DATETIME");
        assert_eq!(m("numeric(12,2)"), "DECIMAL(12,2)");
        assert_eq!(m("character varying(80)"), "VARCHAR(80)");
        assert_eq!(
            map_column_type(Dialect::MySql, Dialect::Postgres, "decimal(10,3)"),
            "numeric(10,3)"
        );
        let p = |t: &str| map_column_type(Dialect::MySql, Dialect::Postgres, t);
        assert_eq!(p("int(11)"), "integer");
        assert_eq!(p("int unsigned"), "bigint");
        assert_eq!(p("bigint(20) unsigned"), "numeric(20,0)");
        assert_eq!(p("tinyint unsigned"), "smallint");
        assert_eq!(p("char(3)"), "char(3)");
        assert_eq!(p("varchar(40)"), "varchar(40)");
        assert_eq!(p("datetime"), "timestamp");
        assert_eq!(p("year"), "smallint");
    }

    fn fk(name: &str, to: &str) -> Constraint {
        Constraint {
            name: name.into(),
            kind: ConstraintKind::ForeignKey {
                columns: vec!["pid".into()],
                ref_schema: None,
                ref_table: to.into(),
                ref_columns: vec!["id".into()],
            },
        }
    }

    #[test]
    fn dependency_levels_and_cycles() {
        let id = || vec![col("id", "int", true)];
        let tables = vec![
            table(
                "order_items",
                id(),
                vec![fk("a", "orders"), fk("b", "products")],
            ),
            table("orders", id(), vec![fk("c", "customers")]),
            table("customers", id(), vec![fk("self", "customers")]),
            table("products", id(), vec![]),
            table("x", id(), vec![fk("d", "y")]),
            table("y", id(), vec![fk("e", "x")]),
            table("ext", id(), vec![fk("f", "not_selected")]),
        ];
        let names = |level: &Vec<usize>| -> Vec<&str> {
            level.iter().map(|&i| tables[i].name.as_str()).collect()
        };
        let levels = dependency_levels(&tables);
        let named: Vec<Vec<&str>> = levels.iter().map(names).collect();
        assert_eq!(
            named,
            [
                vec!["customers", "ext", "products"],
                vec!["orders"],
                vec!["order_items"],
                vec!["x", "y"]
            ]
        );

        let available: HashSet<String> = ["orders".to_string()].into();
        let (sql, skipped) = foreign_key_statements(
            &tables[0],
            Dialect::Postgres,
            "tgt",
            "order_items",
            &available,
        );
        assert_eq!(sql.len(), 1);
        assert!(sql[0].starts_with("ALTER TABLE \"tgt\".\"order_items\" ADD CONSTRAINT \"a\""));
        assert!(
            sql[0].contains("REFERENCES \"tgt\".\"orders\""),
            "{}",
            sql[0]
        );
        assert_eq!(skipped, ["order_items.b → products"]);
    }

    #[test]
    fn names_made_unique_for_the_target() {
        let mut a = table(
            "a",
            vec![col("id", "int", true)],
            vec![
                Constraint {
                    name: "PRIMARY".into(),
                    kind: ConstraintKind::PrimaryKey {
                        columns: vec!["id".into()],
                    },
                },
                Constraint {
                    name: "uq_code".into(),
                    kind: ConstraintKind::Unique {
                        columns: vec!["id".into()],
                    },
                },
            ],
        );
        a.indexes.push(tabula_meta::Index {
            name: "idx_name".into(),
            columns: vec!["id".into()],
            unique: false,
        });
        let mut b = a.clone();
        b.name = "b".into();
        let mut tables = vec![a, b];
        prepare_names(&mut tables, Dialect::MySql, Dialect::Postgres);
        assert_eq!(tables[0].constraints[0].name, "");
        assert_eq!(tables[1].constraints[1].name, "b_uq_code");
        assert_eq!(tables[0].indexes[0].name, "idx_name");
        assert_eq!(tables[1].indexes[0].name, "b_idx_name");
    }
}
