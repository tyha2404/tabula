//! Streaming data compare for large tables: both sides are read ordered by
//! the key and merge-joined, so memory stays bounded by one batch per side
//! plus the differing rows kept for display / the sync script (at most
//! `detail_cap`; beyond that only the counts go on).
//!
//! Both sides must deliver rows in the order of [`cmp_key`]: numbers by
//! value, text and bytes byte-wise, NULLs last. [`ordered_select`] builds a
//! query enforcing that order on every dialect (PostgreSQL `COLLATE "C"`,
//! MySQL `BINARY`, SQLite `COLLATE BINARY`), whatever the server collation.
//! The merge checks the order as it goes and fails instead of reporting
//! wrong differences when a side is out of order.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use futures::StreamExt as _;
use tabula_core::{Connection, Error, QueryEvent, Row, Value};
use tabula_meta::{qual_name, quote_ident};
use tabula_sql::Dialect;

use crate::{DataDiff, DuplicateKey, key_values, rows_equal};

/// Totals of a streaming compare (all rows, not only the kept detail).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffCounts {
    pub source_rows: u64,
    pub target_rows: u64,
    pub equal: u64,
    pub only_in_source: u64,
    pub only_in_target: u64,
    pub different: u64,
    /// Keys occurring more than once on either side.
    pub duplicates: u64,
}

impl DiffCounts {
    /// Rows (keys) that are not equal.
    pub fn differences(&self) -> u64 {
        self.only_in_source + self.only_in_target + self.different + self.duplicates
    }
}

/// Which side the merge needs more rows from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Source,
    Target,
    Done,
}

fn rank(v: &Value) -> u8 {
    match v {
        Value::Bool(_) => 0,
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => 1,
        Value::Text(_) => 2,
        Value::Json(_) => 3,
        Value::Bytes(_) => 4,
        Value::Unsupported(_) => 5,
        Value::Null => 6,
    }
}

/// Split a decimal string into (negative, integer digits, fraction digits)
/// without leading / trailing zeros. `None` when it is not a plain decimal.
fn parse_decimal(s: &str) -> Option<(bool, &str, &str)> {
    let s = s.trim();
    let (neg, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    if int.is_empty() && frac.is_empty()
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    let zero = int.is_empty() && frac.is_empty();
    Some((neg && !zero, int, frac))
}

fn cmp_decimal(a: &str, b: &str) -> Option<Ordering> {
    let (an, ai, af) = parse_decimal(a)?;
    let (bn, bi, bf) = parse_decimal(b)?;
    if an != bn {
        return Some(if an {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let magnitude = ai
        .len()
        .cmp(&bi.len())
        .then_with(|| ai.cmp(bi))
        .then_with(|| af.cmp(bf));
    Some(if an { magnitude.reverse() } else { magnitude })
}

fn as_f64(v: &Value) -> f64 {
    match v {
        Value::Int(i) => *i as f64,
        Value::Float(f) => *f,
        Value::Decimal(s) => s.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

fn cmp_f64(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// Order of two key cells in a merge: booleans, numbers (by value, across
/// integer / float / decimal), text (byte-wise), JSON, bytes, others, NULL.
pub fn cmp_key(a: &Value, b: &Value) -> Ordering {
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Decimal(x), Value::Decimal(y)) => {
            cmp_decimal(x, y).unwrap_or_else(|| cmp_f64(as_f64(a), as_f64(b)))
        }
        (Value::Int(i), Value::Decimal(d)) => {
            cmp_decimal(&i.to_string(), d).unwrap_or_else(|| cmp_f64(as_f64(a), as_f64(b)))
        }
        (Value::Decimal(d), Value::Int(i)) => {
            cmp_decimal(d, &i.to_string()).unwrap_or_else(|| cmp_f64(as_f64(a), as_f64(b)))
        }
        (x, y) if ra == 1 => cmp_f64(as_f64(x), as_f64(y)),
        (Value::Text(x), Value::Text(y))
        | (Value::Json(x), Value::Json(y))
        | (Value::Unsupported(x), Value::Unsupported(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

fn key_cell(row: &Row, i: usize) -> &Value {
    row.get(i).unwrap_or(&Value::Null)
}

fn cmp_rows(a: &Row, b: &Row, keys: &[usize]) -> Ordering {
    if keys.is_empty() {
        let n = a.len().max(b.len());
        for i in 0..n {
            let o = cmp_key(key_cell(a, i), key_cell(b, i));
            if o != Ordering::Equal {
                return o;
            }
        }
        return Ordering::Equal;
    }
    for &i in keys {
        let o = cmp_key(key_cell(a, i), key_cell(b, i));
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Incremental merge-join of two key-ordered row streams (see the module
/// docs). Feed batches with [`push_source`](Self::push_source) /
/// [`push_target`](Self::push_target) (an empty batch ends a side), as
/// [`need`](Self::need) asks.
pub struct MergeCompare {
    key_cols: Vec<usize>,
    detail_cap: usize,
    kept: usize,
    src: VecDeque<Row>,
    tgt: VecDeque<Row>,
    src_done: bool,
    tgt_done: bool,
    last_src: Option<Row>,
    last_tgt: Option<Row>,
    need: Need,
    diff: DataDiff,
    counts: DiffCounts,
}

impl MergeCompare {
    /// `key_cols`: key column indices (all columns when empty);
    /// `detail_cap`: differing rows kept at most (rows of all buckets).
    pub fn new(key_cols: Vec<usize>, detail_cap: usize) -> Self {
        Self {
            key_cols,
            detail_cap,
            kept: 0,
            src: VecDeque::new(),
            tgt: VecDeque::new(),
            src_done: false,
            tgt_done: false,
            last_src: None,
            last_tgt: None,
            need: Need::Source,
            diff: DataDiff::default(),
            counts: DiffCounts::default(),
        }
    }

    pub fn need(&self) -> Need {
        self.need
    }

    pub fn counts(&self) -> DiffCounts {
        self.counts
    }

    /// Whether some differing rows were counted but not kept.
    pub fn truncated(&self) -> bool {
        self.counts.differences() > self.kept_keys()
    }

    fn kept_keys(&self) -> u64 {
        (self.diff.only_in_source.len()
            + self.diff.only_in_target.len()
            + self.diff.different.len()
            + self.diff.duplicates.len()) as u64
    }

    pub fn push_source(&mut self, rows: Vec<Row>) -> Result<Need, Error> {
        if rows.is_empty() {
            self.src_done = true;
        }
        self.counts.source_rows += rows.len() as u64;
        self.src.extend(rows);
        self.advance()
    }

    pub fn push_target(&mut self, rows: Vec<Row>) -> Result<Need, Error> {
        if rows.is_empty() {
            self.tgt_done = true;
        }
        self.counts.target_rows += rows.len() as u64;
        self.tgt.extend(rows);
        self.advance()
    }

    /// The kept differences and the totals.
    pub fn finish(self) -> (DataDiff, DiffCounts) {
        let mut diff = self.diff;
        diff.equal_count = self.counts.equal as usize;
        (diff, self.counts)
    }

    /// Length of the complete key group at the front, `None` when more
    /// rows are needed to know it.
    fn group_len(&self, side: &VecDeque<Row>, done: bool) -> Option<usize> {
        let first = side.front()?;
        let n = side
            .iter()
            .skip(1)
            .position(|r| cmp_rows(r, first, &self.key_cols) != Ordering::Equal);
        match n {
            Some(n) => Some(n + 1),
            None if done => Some(side.len()),
            None => None,
        }
    }

    fn room(&mut self, rows: usize) -> bool {
        if self.kept + rows <= self.detail_cap {
            self.kept += rows;
            true
        } else {
            false
        }
    }

    fn check_order(
        last: &mut Option<Row>,
        next: &Row,
        keys: &[usize],
        side: &str,
    ) -> Result<(), Error> {
        if let Some(prev) = last.as_ref()
            && cmp_rows(prev, next, keys) != Ordering::Less
        {
            return Err(Error::Config(format!(
                "the {side} rows are not in key order (the server sorts the key differently \
                 from the compare): use other key columns"
            )));
        }
        let key = if keys.is_empty() {
            next.clone()
        } else {
            // Keep only the key cells, at their positions.
            let mut k = vec![Value::Null; next.len()];
            for &i in keys {
                if let Some(v) = next.get(i) {
                    k[i] = v.clone();
                }
            }
            k
        };
        *last = Some(key);
        Ok(())
    }

    fn advance(&mut self) -> Result<Need, Error> {
        loop {
            let sg = if self.src.is_empty() && !self.src_done {
                None
            } else if self.src.is_empty() {
                Some(0)
            } else {
                self.group_len(&self.src, self.src_done)
            };
            let Some(sg) = sg else {
                self.need = Need::Source;
                return Ok(self.need);
            };
            let tg = if self.tgt.is_empty() && !self.tgt_done {
                None
            } else if self.tgt.is_empty() {
                Some(0)
            } else {
                self.group_len(&self.tgt, self.tgt_done)
            };
            let Some(tg) = tg else {
                self.need = Need::Target;
                return Ok(self.need);
            };
            if sg == 0 && tg == 0 {
                self.need = Need::Done;
                return Ok(self.need);
            }
            let ord = match (sg, tg) {
                (0, _) => Ordering::Greater,
                (_, 0) => Ordering::Less,
                _ => cmp_rows(&self.src[0], &self.tgt[0], &self.key_cols),
            };
            let s_rows: Vec<Row> = if ord != Ordering::Greater {
                Self::check_order(&mut self.last_src, &self.src[0], &self.key_cols, "source")?;
                self.src.drain(..sg).collect()
            } else {
                Vec::new()
            };
            let t_rows: Vec<Row> = if ord != Ordering::Less {
                Self::check_order(&mut self.last_tgt, &self.tgt[0], &self.key_cols, "target")?;
                self.tgt.drain(..tg).collect()
            } else {
                Vec::new()
            };
            self.record(s_rows, t_rows);
        }
    }

    fn record(&mut self, mut s: Vec<Row>, mut t: Vec<Row>) {
        match (s.len(), t.len()) {
            (1, 0) => {
                self.counts.only_in_source += 1;
                if self.room(1) {
                    self.diff.only_in_source.push(s.pop().unwrap_or_default());
                }
            }
            (0, 1) => {
                self.counts.only_in_target += 1;
                if self.room(1) {
                    self.diff.only_in_target.push(t.pop().unwrap_or_default());
                }
            }
            (1, 1) => {
                let (a, b) = (s.pop().unwrap_or_default(), t.pop().unwrap_or_default());
                if rows_equal(&a, &b) {
                    self.counts.equal += 1;
                } else {
                    self.counts.different += 1;
                    if self.room(2) {
                        self.diff.different.push((a, b));
                    }
                }
            }
            _ => {
                self.counts.duplicates += 1;
                if self.room(s.len() + t.len()) {
                    let first = s.first().or(t.first()).cloned().unwrap_or_default();
                    self.diff.duplicates.push(DuplicateKey {
                        key: key_values(&first, &self.key_cols),
                        source_rows: s,
                        target_rows: t,
                    });
                }
            }
        }
    }
}

/// Whether a column of `type_name` is ordered natively in a merge (its
/// values compare the same way on the server and in [`cmp_key`]); other
/// columns are ordered by their text / bytes.
fn native_order(dialect: Dialect, type_name: &str) -> bool {
    let t = type_name.trim().to_ascii_lowercase();
    let base = t.split(['(', ' ']).next().unwrap_or("");
    let numeric = matches!(
        base,
        "smallint"
            | "integer"
            | "int"
            | "bigint"
            | "int2"
            | "int4"
            | "int8"
            | "tinyint"
            | "mediumint"
            | "numeric"
            | "decimal"
            | "real"
            | "float"
            | "float4"
            | "float8"
            | "double"
            | "serial"
            | "bigserial"
            | "smallserial"
    );
    let temporal = matches!(
        base,
        "date" | "time" | "timestamp" | "timestamptz" | "datetime" | "year"
    );
    match dialect {
        Dialect::Postgres => {
            numeric || temporal || matches!(base, "boolean" | "bool" | "uuid" | "bytea")
        }
        Dialect::MySql => {
            numeric
                || temporal
                || matches!(
                    base,
                    "binary"
                        | "varbinary"
                        | "blob"
                        | "tinyblob"
                        | "mediumblob"
                        | "longblob"
                        | "bit"
                )
        }
        // SQLite: `COLLATE BINARY` is harmless on numbers.
        Dialect::Sqlite | Dialect::Generic => false,
    }
}

/// `ORDER BY` term for one key column, NULLs last, in merge order.
fn order_term(dialect: Dialect, column: &str, type_name: &str) -> String {
    let q = quote_ident(dialect, column);
    let native = native_order(dialect, type_name);
    match dialect {
        Dialect::Postgres if native => format!("{q} NULLS LAST"),
        Dialect::Postgres => format!("{q}::text COLLATE \"C\" NULLS LAST"),
        Dialect::MySql if native => format!("({q} IS NULL), {q}"),
        Dialect::MySql => format!("({q} IS NULL), BINARY {q}"),
        Dialect::Sqlite | Dialect::Generic => format!("({q} IS NULL), {q} COLLATE BINARY"),
    }
}

/// `SELECT columns FROM schema.table ORDER BY keys` in the order the merge
/// expects. `keys` are `(column, declared type)` pairs.
pub fn ordered_select(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    keys: &[(String, String)],
) -> String {
    let list: Vec<String> = columns.iter().map(|c| quote_ident(dialect, c)).collect();
    let order: Vec<String> = keys
        .iter()
        .map(|(c, t)| order_term(dialect, c, t))
        .collect();
    format!(
        "SELECT {} FROM {} ORDER BY {}",
        list.join(", "),
        qual_name(dialect, schema, table),
        order.join(", ")
    )
}

/// Progress of [`compare_streams`]: rows read per side, and a cancel flag.
#[derive(Debug, Default)]
pub struct CompareProgress {
    pub source_rows: AtomicU64,
    pub target_rows: AtomicU64,
    pub different: AtomicU64,
    pub cancel: AtomicBool,
}

impl CompareProgress {
    pub fn cancel(&self) {
        self.cancel.store(true, AtomicOrdering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(AtomicOrdering::Relaxed)
    }
}

/// Run `src_sql` and `tgt_sql` (both key-ordered, e.g. from
/// [`ordered_select`], with the same column list) and merge-join them.
pub async fn compare_streams(
    source: Arc<dyn Connection>,
    src_sql: &str,
    target: Arc<dyn Connection>,
    tgt_sql: &str,
    key_cols: Vec<usize>,
    detail_cap: usize,
    progress: &CompareProgress,
) -> tabula_core::Result<(DataDiff, DiffCounts, bool)> {
    const BATCH: usize = 5000;
    let mut s_stream = source.execute(src_sql, BATCH).await?;
    let mut t_stream = target.execute(tgt_sql, BATCH).await?;
    let mut merge = MergeCompare::new(key_cols, detail_cap);
    loop {
        if progress.cancelled() {
            return Err(Error::Cancelled);
        }
        let need = merge.need();
        let stream = match need {
            Need::Done => break,
            Need::Source => &mut s_stream,
            Need::Target => &mut t_stream,
        };
        let batch = loop {
            match stream.next().await {
                None => break Vec::new(),
                Some(Ok(QueryEvent::Rows(rows))) if !rows.is_empty() => break rows,
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e),
            }
        };
        let n = batch.len() as u64;
        if need == Need::Source {
            progress.source_rows.fetch_add(n, AtomicOrdering::Relaxed);
            merge.push_source(batch)?;
        } else {
            progress.target_rows.fetch_add(n, AtomicOrdering::Relaxed);
            merge.push_target(batch)?;
        }
        progress
            .different
            .store(merge.counts().differences(), AtomicOrdering::Relaxed);
    }
    let truncated = merge.truncated();
    let (diff, counts) = merge.finish();
    Ok((diff, counts, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare_rows;

    fn row(id: i64, v: &str) -> Row {
        vec![Value::Int(id), Value::Text(v.into())]
    }

    fn run(src: &[Row], tgt: &[Row], batch: usize, cap: usize) -> (DataDiff, DiffCounts, bool) {
        let mut m = MergeCompare::new(vec![0], cap);
        let (mut si, mut ti) = (0, 0);
        loop {
            match m.need() {
                Need::Done => break,
                Need::Source => {
                    let end = (si + batch).min(src.len());
                    m.push_source(src[si..end].to_vec()).unwrap();
                    si = end;
                }
                Need::Target => {
                    let end = (ti + batch).min(tgt.len());
                    m.push_target(tgt[ti..end].to_vec()).unwrap();
                    ti = end;
                }
            }
        }
        let t = m.truncated();
        let (d, c) = m.finish();
        (d, c, t)
    }

    #[test]
    fn merge_matches_in_memory_compare() {
        let src: Vec<Row> = (0..1000)
            .filter(|i| i % 7 != 0)
            .map(|i| row(i, if i % 11 == 0 { "changed" } else { "same" }))
            .collect();
        let mut tgt: Vec<Row> = (0..1000)
            .filter(|i| i % 13 != 0)
            .map(|i| row(i, "same"))
            .collect();
        // a duplicate key in the target
        tgt.insert(5, row(6, "dup"));
        for batch in [1, 3, 64, 5000] {
            let (d, c, truncated) = run(&src, &tgt, batch, usize::MAX);
            let expected = compare_rows(&src, &tgt, &[0]);
            assert_eq!(d.only_in_source, expected.only_in_source, "batch {batch}");
            assert_eq!(d.only_in_target, expected.only_in_target);
            assert_eq!(d.different, expected.different);
            assert_eq!(d.duplicates, expected.duplicates);
            assert_eq!(d.equal_count, expected.equal_count);
            assert_eq!(c.source_rows, src.len() as u64);
            assert_eq!(c.target_rows, tgt.len() as u64);
            assert!(!truncated);
        }
    }

    #[test]
    fn detail_is_capped_but_counted() {
        let src: Vec<Row> = (0..100).map(|i| row(i, "a")).collect();
        let tgt: Vec<Row> = (0..100).map(|i| row(i, "b")).collect();
        let (d, c, truncated) = run(&src, &tgt, 7, 10);
        assert_eq!(c.different, 100);
        assert_eq!(d.different.len(), 5, "two rows per pair");
        assert!(truncated);
    }

    #[test]
    fn out_of_order_input_is_an_error() {
        let mut m = MergeCompare::new(vec![0], 10);
        m.push_source(vec![row(2, "x"), row(1, "y")]).unwrap();
        let r = m.push_target(vec![row(2, "x"), row(3, "z")]);
        let r = r.and_then(|_| m.push_target(Vec::new()));
        let r = r.and_then(|_| m.push_source(Vec::new()));
        assert!(r.is_err());
    }

    #[test]
    fn key_order_across_types() {
        let d = |s: &str| Value::Decimal(s.into());
        assert_eq!(cmp_key(&d("10.5"), &d("9.75")), Ordering::Greater);
        assert_eq!(cmp_key(&d("-10"), &d("-9.5")), Ordering::Less);
        assert_eq!(cmp_key(&d("1.50"), &d("1.5")), Ordering::Equal);
        assert_eq!(cmp_key(&Value::Int(2), &d("2.000")), Ordering::Equal);
        assert_eq!(cmp_key(&Value::Int(2), &Value::Float(2.5)), Ordering::Less);
        assert_eq!(
            cmp_key(&Value::Text("B".into()), &Value::Text("a".into())),
            Ordering::Less,
            "byte order, not a linguistic collation"
        );
        assert_eq!(
            cmp_key(&Value::Null, &Value::Text("z".into())),
            Ordering::Greater
        );
        assert_eq!(
            cmp_key(&Value::Int(9), &Value::Text("0".into())),
            Ordering::Less
        );
    }

    #[test]
    fn ordered_select_enforces_byte_order() {
        let cols = vec!["id".to_string(), "code".to_string()];
        let keys = vec![("code".to_string(), "character varying(20)".to_string())];
        assert_eq!(
            ordered_select(Dialect::Postgres, Some("s"), "t", &cols, &keys),
            "SELECT \"id\", \"code\" FROM \"s\".\"t\" ORDER BY \"code\"::text COLLATE \"C\" NULLS LAST"
        );
        assert_eq!(
            ordered_select(Dialect::MySql, Some("db"), "t", &cols, &keys),
            "SELECT `id`, `code` FROM `db`.`t` ORDER BY (`code` IS NULL), BINARY `code`"
        );
        let int_key = vec![("id".to_string(), "integer".to_string())];
        assert!(
            ordered_select(Dialect::Postgres, None, "t", &cols, &int_key)
                .ends_with("ORDER BY \"id\" NULLS LAST")
        );
        assert!(
            ordered_select(Dialect::Sqlite, Some("main"), "t", &cols, &int_key)
                .ends_with("ORDER BY (\"id\" IS NULL), \"id\" COLLATE BINARY")
        );
    }
}
