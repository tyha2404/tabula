//! Result-set storage behind the grid: rows kept in immutable batches (cheap
//! to snapshot for export), plus a client-side sort and filter view.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use tabula_core::{Column, Row, Value};

#[derive(Default)]
pub struct ResultData {
    pub columns: Vec<Column>,
    batches: Vec<Arc<Vec<Row>>>,
    /// Index of the first row of each batch.
    starts: Vec<usize>,
    len: usize,
    /// Visible rows as data indices; `None` means all rows in order.
    view: Option<Vec<usize>>,
    sort: Option<(usize, bool)>,
    filter: Option<Filter>,
    /// Per-column filters (from the column headers), combined with AND.
    column_filters: BTreeMap<usize, ColumnFilter>,
}

/// How a cell is compared in column filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FilterOp {
    Contains,
    NotContains,
    Equals,
    NotEquals,
    StartsWith,
    EndsWith,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    IsNull,
    IsNotNull,
    /// JSON has the path (`a.b.0`), or holds a value there (`a.b = x`).
    JsonPath,
    /// Array (PostgreSQL or JSON) has this element.
    HasItem,
}

impl FilterOp {
    pub const ALL: [FilterOp; 14] = [
        FilterOp::Contains,
        FilterOp::NotContains,
        FilterOp::Equals,
        FilterOp::NotEquals,
        FilterOp::StartsWith,
        FilterOp::EndsWith,
        FilterOp::Less,
        FilterOp::LessOrEqual,
        FilterOp::Greater,
        FilterOp::GreaterOrEqual,
        FilterOp::IsNull,
        FilterOp::IsNotNull,
        FilterOp::JsonPath,
        FilterOp::HasItem,
    ];

    /// Whether the operator compares against a typed value.
    pub fn takes_value(self) -> bool {
        !matches!(self, FilterOp::IsNull | FilterOp::IsNotNull)
    }

    pub fn symbol(self) -> &'static str {
        match self {
            FilterOp::Contains => "contains",
            FilterOp::NotContains => "does not contain",
            FilterOp::Equals => "=",
            FilterOp::NotEquals => "≠",
            FilterOp::StartsWith => "starts with",
            FilterOp::EndsWith => "ends with",
            FilterOp::Less => "<",
            FilterOp::LessOrEqual => "≤",
            FilterOp::Greater => ">",
            FilterOp::GreaterOrEqual => "≥",
            FilterOp::IsNull => "is NULL",
            FilterOp::IsNotNull => "is not NULL",
            FilterOp::JsonPath => "JSON path (a.b = x)",
            FilterOp::HasItem => "array has item",
        }
    }
}

impl std::fmt::Display for FilterOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.symbol())
    }
}

/// The structured form of a cell: JSON as is, a PostgreSQL array literal
/// as a JSON array.
fn structured(v: &Value) -> Option<serde_json::Value> {
    match v {
        Value::Json(j) => serde_json::from_str(j).ok(),
        Value::Text(t) => tabula_core::structured::parse_pg_array(t).or_else(|| {
            serde_json::from_str(t)
                .ok()
                .filter(|j: &serde_json::Value| !j.is_string())
        }),
        _ => None,
    }
}

/// Text of a JSON scalar as compared by the filters (strings unquoted).
fn scalar_text(j: &serde_json::Value) -> String {
    match j {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn json_path_matches(v: &Value, filter: &str) -> bool {
    let (path, wanted) = tabula_sql::split_json_filter(filter);
    let Some(mut node) = structured(v) else {
        return false;
    };
    for seg in &path {
        node = match node {
            serde_json::Value::Object(mut map) => match map.remove(seg) {
                Some(n) => n,
                None => return false,
            },
            serde_json::Value::Array(mut items) => match seg.parse::<usize>() {
                Ok(i) if i < items.len() => items.swap_remove(i),
                _ => return false,
            },
            _ => return false,
        };
    }
    match wanted {
        None => !node.is_null(),
        Some(w) => scalar_text(&node).eq_ignore_ascii_case(&w),
    }
}

fn has_item(v: &Value, needle: &str) -> bool {
    fn walk(j: &serde_json::Value, needle: &str) -> bool {
        match j {
            serde_json::Value::Array(items) => items.iter().any(|i| match i {
                serde_json::Value::Array(_) => walk(i, needle),
                other => scalar_text(other).eq_ignore_ascii_case(needle),
            }),
            _ => false,
        }
    }
    structured(v).is_some_and(|j| walk(&j, needle.trim()))
}

/// A filter set on one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnFilter {
    Condition {
        op: FilterOp,
        value: String,
    },
    /// Keep rows whose value is one of these (`None` = NULL), by display text.
    Values(BTreeSet<Option<String>>),
}

impl ColumnFilter {
    fn matches(&self, v: &Value) -> bool {
        match self {
            ColumnFilter::Values(keep) => keep.contains(&value_key(v)),
            ColumnFilter::Condition { op, value } => {
                let is_null = matches!(v, Value::Null);
                match op {
                    FilterOp::IsNull => return is_null,
                    FilterOp::IsNotNull => return !is_null,
                    _ if is_null => return false,
                    _ => {}
                }
                match op {
                    FilterOp::JsonPath => return json_path_matches(v, value),
                    FilterOp::HasItem => return has_item(v, value),
                    _ => {}
                }
                let text = v.display().to_lowercase();
                let needle = value.to_lowercase();
                let ordering = || match (number_of(v), needle.trim().parse::<f64>()) {
                    (Some(x), Ok(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                    _ => text.as_str().cmp(needle.as_str()),
                };
                match op {
                    FilterOp::Contains => text.contains(&needle),
                    FilterOp::NotContains => !text.contains(&needle),
                    FilterOp::StartsWith => text.starts_with(&needle),
                    FilterOp::EndsWith => text.ends_with(&needle),
                    FilterOp::Equals => ordering() == Ordering::Equal,
                    FilterOp::NotEquals => ordering() != Ordering::Equal,
                    FilterOp::Less => ordering() == Ordering::Less,
                    FilterOp::LessOrEqual => ordering() != Ordering::Greater,
                    FilterOp::Greater => ordering() == Ordering::Greater,
                    FilterOp::GreaterOrEqual => ordering() != Ordering::Less,
                    FilterOp::IsNull
                    | FilterOp::IsNotNull
                    | FilterOp::JsonPath
                    | FilterOp::HasItem => unreachable!(),
                }
            }
        }
    }

    /// Short description for the active-filter chips.
    pub fn describe(&self) -> String {
        match self {
            ColumnFilter::Condition { op, value } if op.takes_value() => {
                format!("{op} {value:?}")
            }
            ColumnFilter::Condition { op, .. } => op.to_string(),
            ColumnFilter::Values(keep) => {
                let names: Vec<String> = keep
                    .iter()
                    .take(3)
                    .map(|k| k.clone().unwrap_or_else(|| "NULL".into()))
                    .collect();
                if keep.len() > 3 {
                    format!("in {} (+{})", names.join(", "), keep.len() - 3)
                } else {
                    format!("in {}", names.join(", "))
                }
            }
        }
    }
}

/// Key of a value in value-list filters.
pub fn value_key(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        v => Some(v.display().into_owned()),
    }
}

fn number_of(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Decimal(d) => d.parse().ok(),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Filter {
    needle: String,
    column: Option<usize>,
}

impl ResultData {
    pub fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            ..Self::default()
        }
    }

    /// Total rows received.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Rows currently visible (after filtering).
    pub fn visible_len(&self) -> usize {
        self.view.as_ref().map_or(self.len, Vec::len)
    }

    pub fn is_filtered(&self) -> bool {
        self.filter.is_some() || !self.column_filters.is_empty()
    }

    pub fn column_filter(&self, col: usize) -> Option<&ColumnFilter> {
        self.column_filters.get(&col)
    }

    pub fn column_filters(&self) -> &BTreeMap<usize, ColumnFilter> {
        &self.column_filters
    }

    pub fn set_column_filter(&mut self, col: usize, filter: Option<ColumnFilter>) {
        match filter {
            Some(f) => self.column_filters.insert(col, f),
            None => self.column_filters.remove(&col),
        };
        self.refresh();
    }

    pub fn clear_column_filters(&mut self) {
        self.column_filters.clear();
        self.refresh();
    }

    /// Whether a row passes the quick filter and the column filters,
    /// optionally ignoring one column's filter.
    fn passes(&self, row: &Row, except: Option<usize>) -> bool {
        self.filter.as_ref().is_none_or(|f| f.matches(row))
            && self
                .column_filters
                .iter()
                .filter(|(c, _)| Some(**c) != except)
                .all(|(c, f)| row.get(*c).is_some_and(|v| f.matches(v)))
    }

    /// Distinct values of a column among the rows the *other* filters keep
    /// (so a column's own value list never hides its choices), with counts,
    /// NULL first then in value order. Also says whether `limit` cut it.
    pub fn distinct_values(
        &self,
        col: usize,
        limit: usize,
    ) -> (Vec<(Option<String>, usize)>, bool) {
        let mut counts: HashMap<Option<String>, (usize, usize)> = HashMap::new();
        for ix in 0..self.len {
            let row = self.row(ix);
            if !self.passes(row, Some(col)) {
                continue;
            }
            counts.entry(value_key(&row[col])).or_insert((0, ix)).0 += 1;
        }
        let mut values: Vec<(Option<String>, usize, usize)> =
            counts.into_iter().map(|(k, (n, ix))| (k, n, ix)).collect();
        values.sort_by(|a, b| match (&a.0, &b.0) {
            (None, None) => Ordering::Equal,
            (None, _) => Ordering::Less,
            (_, None) => Ordering::Greater,
            _ => compare(&self.row(a.2)[col], &self.row(b.2)[col]),
        });
        let truncated = values.len() > limit;
        values.truncate(limit);
        (
            values.into_iter().map(|(k, n, _)| (k, n)).collect(),
            truncated,
        )
    }

    pub fn push(&mut self, rows: Vec<Row>) {
        if rows.is_empty() {
            return;
        }
        let first = self.len;
        self.starts.push(first);
        self.len += rows.len();
        self.batches.push(Arc::new(rows));
        // New rows join the view unsorted until the next refresh.
        if self.view.is_some() {
            let new: Vec<usize> = (first..self.len)
                .filter(|&ix| self.passes(self.row(ix), None))
                .collect();
            if let Some(view) = &mut self.view {
                view.extend(new);
            }
        }
    }

    pub(crate) fn row(&self, data_ix: usize) -> &Row {
        row_at(&self.batches, &self.starts, data_ix)
    }

    /// Row at a visible position.
    pub fn visible_row(&self, view_ix: usize) -> &Row {
        self.row(self.data_index(view_ix))
    }

    /// Data index (stable under sort / filter) of a visible position.
    pub fn data_index(&self, view_ix: usize) -> usize {
        self.view.as_ref().map_or(view_ix, |v| v[view_ix])
    }

    /// Row by data index.
    pub fn data_row(&self, data_ix: usize) -> &Row {
        self.row(data_ix)
    }

    /// Replace a row (after saving an edit). Copies its batch only if a
    /// snapshot still shares it.
    pub fn replace_row(&mut self, data_ix: usize, row: Row) {
        let batch = self.starts.partition_point(|&s| s <= data_ix) - 1;
        let offset = data_ix - self.starts[batch];
        Arc::make_mut(&mut self.batches[batch])[offset] = row;
    }

    /// Remove rows by data index (after saving deletes); indices shift.
    pub fn remove_rows(&mut self, data_ixs: &std::collections::BTreeSet<usize>) {
        if data_ixs.is_empty() {
            return;
        }
        let kept: Vec<Row> = (0..self.len)
            .filter(|ix| !data_ixs.contains(ix))
            .map(|ix| self.row(ix).clone())
            .collect();
        self.batches.clear();
        self.starts.clear();
        self.len = 0;
        self.view = None;
        self.push(kept);
        self.refresh();
    }

    /// The current sort: `Some((column, descending))`.
    pub fn sort(&self) -> Option<(usize, bool)> {
        self.sort
    }

    /// `Some((column, descending))` or `None` for data order.
    pub fn set_sort(&mut self, sort: Option<(usize, bool)>) {
        self.sort = sort;
        self.refresh();
    }

    /// Filter by text: `needle` matches any column, `column: needle` one column.
    pub fn set_filter(&mut self, text: &str) {
        self.filter = Filter::parse(text, &self.columns);
        self.refresh();
    }

    /// Recompute the view from the sort and filter.
    pub fn refresh(&mut self) {
        if self.sort.is_none() && !self.is_filtered() {
            self.view = None;
            return;
        }
        let mut view: Vec<usize> = if self.is_filtered() {
            (0..self.len)
                .filter(|&ix| self.passes(self.row(ix), None))
                .collect()
        } else {
            (0..self.len).collect()
        };
        if let Some((col, descending)) = self.sort {
            view.sort_by(|&a, &b| {
                let ord = compare(&self.row(a)[col], &self.row(b)[col]);
                if descending { ord.reverse() } else { ord }
            });
        }
        self.view = Some(view);
    }

    /// Estimate a column width from its header and the first rows.
    pub fn estimate_width(&self, col_ix: usize) -> f32 {
        const CHAR: f32 = 7.5;
        // The header holds the name (bold) over the type, a key icon and the
        // filter and sort buttons: the name must fit, the type may truncate.
        const HEADER_BUTTONS: f32 = 84.;
        let name = self.columns[col_ix].name.chars().count() as f32 * (CHAR + 0.8);
        let kind = (self.columns[col_ix].type_name.chars().count() as f32 * 6.0).min(160.);
        let header = name.max(kind) + HEADER_BUTTONS;
        let widest = (0..self.len.min(100))
            .map(|ix| self.row(ix)[col_ix].display().chars().count())
            .max()
            .unwrap_or(0) as f32
            * CHAR
            + 24.;
        header.max(widest).clamp(90., 420.)
    }

    /// A cheap, thread-safe copy of the visible rows (for export).
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            columns: self.columns.clone(),
            batches: self.batches.clone(),
            starts: self.starts.clone(),
            len: self.len,
            view: self.view.clone(),
        }
    }
}

fn row_at<'a>(batches: &'a [Arc<Vec<Row>>], starts: &[usize], data_ix: usize) -> &'a Row {
    let batch = starts.partition_point(|&s| s <= data_ix) - 1;
    &batches[batch][data_ix - starts[batch]]
}

/// Visible rows frozen at one moment; `Send` so it can be written off-thread.
pub struct Snapshot {
    pub columns: Vec<Column>,
    batches: Vec<Arc<Vec<Row>>>,
    starts: Vec<usize>,
    len: usize,
    view: Option<Vec<usize>>,
}

impl Snapshot {
    pub fn len(&self) -> usize {
        self.view.as_ref().map_or(self.len, Vec::len)
    }

    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        let count = self.len();
        (0..count).map(move |i| {
            let data_ix = self.view.as_ref().map_or(i, |v| v[i]);
            row_at(&self.batches, &self.starts, data_ix)
        })
    }
}

impl Filter {
    fn parse(text: &str, columns: &[Column]) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if let Some((name, needle)) = text.split_once(':')
            && let Some(col) = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name.trim()))
        {
            return Some(Self {
                needle: needle.trim().to_lowercase(),
                column: Some(col),
            });
        }
        Some(Self {
            needle: text.to_lowercase(),
            column: None,
        })
    }

    fn matches(&self, row: &Row) -> bool {
        let hit = |v: &Value| v.display().to_lowercase().contains(&self.needle);
        match self.column {
            Some(col) => row.get(col).is_some_and(hit),
            None => row.iter().any(hit),
        }
    }
}

/// Order for sorting: numbers numerically, text case-insensitively, NULLs last.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    fn number(v: &Value) -> Option<f64> {
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Decimal(d) => d.parse().ok(),
            _ => None,
        }
    }
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            _ => {
                let (x, y) = (a.display(), b.display());
                x.to_lowercase()
                    .cmp(&y.to_lowercase())
                    .then_with(|| x.cmp(&y))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> ResultData {
        let mut d = ResultData::new(vec![
            Column {
                name: "id".into(),
                type_name: "int4".into(),
            },
            Column {
                name: "name".into(),
                type_name: "text".into(),
            },
        ]);
        d.push(vec![
            vec![Value::Int(3), Value::Text("carol".into())],
            vec![Value::Int(1), Value::Text("Alice".into())],
        ]);
        d.push(vec![
            vec![Value::Null, Value::Text("bob".into())],
            vec![Value::Int(2), Value::Null],
        ]);
        d
    }

    fn ids(d: &ResultData) -> Vec<Value> {
        (0..d.visible_len())
            .map(|i| d.visible_row(i)[0].clone())
            .collect()
    }

    #[test]
    fn batches_are_addressed_in_order() {
        let d = data();
        assert_eq!(d.len(), 4);
        assert_eq!(
            ids(&d),
            [Value::Int(3), Value::Int(1), Value::Null, Value::Int(2)]
        );
    }

    #[test]
    fn sorts_with_nulls_last() {
        let mut d = data();
        d.set_sort(Some((0, false)));
        assert_eq!(
            ids(&d),
            [Value::Int(1), Value::Int(2), Value::Int(3), Value::Null]
        );
        d.set_sort(Some((1, false)));
        let names: Vec<_> = (0..4)
            .map(|i| d.visible_row(i)[1].display().into_owned())
            .collect();
        assert_eq!(names, ["Alice", "bob", "carol", "NULL"]);
        d.set_sort(None);
        assert_eq!(ids(&d)[0], Value::Int(3));
    }

    #[test]
    fn filters_any_or_one_column() {
        let mut d = data();
        d.set_filter("AL");
        assert_eq!(ids(&d), [Value::Int(1)]);
        d.set_filter("name: o");
        assert_eq!(ids(&d), [Value::Int(3), Value::Null]);
        d.set_filter("id:2");
        assert_eq!(ids(&d), [Value::Int(2)]);
        d.set_filter("null");
        assert_eq!(d.visible_len(), 2);
        d.set_filter("  ");
        assert_eq!(d.visible_len(), 4);
    }

    #[test]
    fn new_rows_respect_the_filter_and_snapshot_follows_view() {
        let mut d = data();
        d.set_filter("x");
        d.push(vec![
            vec![Value::Int(9), Value::Text("xavier".into())],
            vec![Value::Int(8), Value::Text("no".into())],
        ]);
        assert_eq!(ids(&d), [Value::Int(9)]);
        let snap = d.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap.rows().next().unwrap()[1], Value::Text("xavier".into()));
    }

    #[test]
    fn replace_and_remove_rows() {
        let mut d = data();
        let snap = d.snapshot();
        d.set_sort(Some((0, false)));
        assert_eq!(d.data_index(0), 1); // id 1 is the second row
        d.replace_row(1, vec![Value::Int(7), Value::Text("al".into())]);
        // The snapshot keeps the old value; the data has the new one.
        assert_eq!(snap.rows().nth(1).unwrap()[0], Value::Int(1));
        assert_eq!(d.data_row(1)[0], Value::Int(7));
        d.remove_rows(&[0, 2].into_iter().collect());
        assert_eq!(d.len(), 2);
        assert_eq!(ids(&d), [Value::Int(2), Value::Int(7)]); // still sorted
    }

    #[test]
    fn column_filters_combine() {
        let mut d = data(); // ids 3, 1, NULL, 2; names carol, Alice, bob, NULL
        let cond = |op, value: &str| ColumnFilter::Condition {
            op,
            value: value.into(),
        };
        d.set_column_filter(0, Some(cond(FilterOp::Greater, "1")));
        assert_eq!(ids(&d), [Value::Int(3), Value::Int(2)]); // numeric, NULL excluded
        d.set_column_filter(1, Some(cond(FilterOp::IsNotNull, "")));
        assert_eq!(ids(&d), [Value::Int(3)]);
        d.set_column_filter(0, None);
        d.set_column_filter(1, Some(cond(FilterOp::StartsWith, "B")));
        assert_eq!(ids(&d), [Value::Null]);
        d.set_column_filter(1, Some(cond(FilterOp::LessOrEqual, "bob")));
        assert_eq!(ids(&d), [Value::Int(1), Value::Null]); // "alice", "bob"
        d.set_column_filter(
            1,
            Some(ColumnFilter::Values(
                [None, Some("carol".into())].into_iter().collect(),
            )),
        );
        assert_eq!(ids(&d), [Value::Int(3), Value::Int(2)]);
        // With the quick filter on top.
        d.set_filter("car");
        assert_eq!(ids(&d), [Value::Int(3)]);
        d.set_filter("");
        // Distinct values ignore the column's own filter but not the others.
        d.set_column_filter(0, Some(cond(FilterOp::NotEquals, "3")));
        let (values, truncated) = d.distinct_values(1, 10);
        assert!(!truncated);
        // (bob's id is NULL: like SQL, NULL never passes a comparison.)
        assert_eq!(values, [(None, 1), (Some("Alice".into()), 1)]);
        d.set_column_filter(0, None);
        assert!(d.distinct_values(1, 2).1);
        d.clear_column_filters();
        assert_eq!(d.visible_len(), 4);
        assert!(!d.is_filtered());
    }

    #[test]
    fn mixed_numeric_comparison() {
        assert_eq!(
            compare(&Value::Decimal("10.5".into()), &Value::Int(9)),
            Ordering::Greater
        );
        assert_eq!(
            compare(&Value::Float(-1.0), &Value::Decimal("0".into())),
            Ordering::Less
        );
    }

    #[test]
    fn json_and_array_filters() {
        let doc = Value::Json(r#"{"stats":{"likes":[1,2]},"lang":"vi"}"#.into());
        let path = |f: &str| ColumnFilter::Condition {
            op: FilterOp::JsonPath,
            value: f.into(),
        };
        let item = |f: &str| ColumnFilter::Condition {
            op: FilterOp::HasItem,
            value: f.into(),
        };
        assert!(path("stats.likes.1").matches(&doc));
        assert!(path("lang = VI").matches(&doc));
        assert!(!path("lang = en").matches(&doc));
        assert!(!path("missing").matches(&doc));
        let arr = Value::Text(r#"{news,"hot topic"}"#.into());
        assert!(item("hot topic").matches(&arr));
        assert!(!item("cold").matches(&arr));
        assert!(item("3").matches(&Value::Text("{{1,2},{3,4}}".into())));
        assert!(item("2").matches(&Value::Json("[1, 2]".into())));
        assert!(!item("x").matches(&Value::Text("plain".into())));
    }
}
