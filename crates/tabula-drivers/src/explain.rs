//! Normalized query execution plan representation across PostgreSQL, MySQL, and SQLite.
//!
//! # Getting a plan safely
//!
//! `EXPLAIN ANALYZE` (PostgreSQL) really *executes* the statement: on an
//! `INSERT` / `UPDATE` / `DELETE` / `MERGE`, a `CREATE TABLE ... AS`, or a
//! `SELECT` calling a function that writes, the data changes. Two APIs keep
//! that from happening:
//!
//! * [`run_explain`] (recommended) runs the whole thing on a connection and,
//!   when analyzing on PostgreSQL, wraps it in a transaction that is always
//!   rolled back (`BEGIN; EXPLAIN (ANALYZE ...) ...; ROLLBACK`, or a
//!   savepoint when [`ExplainOptions::in_transaction`] says a transaction is
//!   already open). [`explain_script`] returns those statements for callers
//!   that run them themselves.
//! * [`explain_sql`] builds a single statement and refuses `analyze` for
//!   statements that may modify data ([`may_modify_data`]). It cannot see
//!   inside functions, so prefer [`run_explain`].
//!
//! MySQL (`EXPLAIN FORMAT=JSON`) and SQLite (`EXPLAIN QUERY PLAN`) never
//! execute the statement; `analyze` is ignored for them (MySQL's own
//! `EXPLAIN ANALYZE` executes the statement and only produces a text tree).

use futures::StreamExt;
use tabula_core::{Connection, DriverKind, Error, QueryEvent, Result as CoreResult, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub op: String,
    pub relation: Option<String>,
    pub cost: Option<f64>,
    pub rows: Option<f64>,
    pub time_ms: Option<f64>,
    pub detail: Option<String>,
    pub children: Vec<PlanNode>,
}

impl PlanNode {
    fn new(op: impl Into<String>) -> Self {
        Self {
            op: op.into(),
            relation: None,
            cost: None,
            rows: None,
            time_ms: None,
            detail: None,
            children: Vec::new(),
        }
    }

    /// Return the maximum cost in this subtree (used to highlight the most expensive node).
    pub fn max_cost(&self) -> f64 {
        let mut m = self.cost.unwrap_or(0.0);
        for c in &self.children {
            m = m.max(c.max_cost());
        }
        m
    }

    /// Number of nodes in this subtree, this one included.
    pub fn node_count(&self) -> usize {
        1 + self
            .children
            .iter()
            .map(PlanNode::node_count)
            .sum::<usize>()
    }

    /// Every relation named in this subtree, depth first.
    pub fn relations(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.collect_relations(&mut out);
        out
    }

    fn collect_relations<'a>(&'a self, out: &mut Vec<&'a str>) {
        if let Some(r) = &self.relation {
            out.push(r);
        }
        for c in &self.children {
            c.collect_relations(out);
        }
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(&self.to_json_value())
    }

    fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "op": self.op,
            "relation": self.relation,
            "cost": self.cost,
            "rows": self.rows,
            "time_ms": self.time_ms,
            "detail": self.detail,
            "children": self.children.iter().map(|c| c.to_json_value()).collect::<Vec<_>>(),
        })
    }
}

// ----- Building EXPLAIN statements --------------------------------------------

/// How to explain a statement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExplainOptions {
    /// Execute the statement to report actual times and row counts
    /// (PostgreSQL only; ignored elsewhere).
    pub analyze: bool,
    /// The connection is already inside an explicit transaction: protect
    /// the analyzed statement with a savepoint instead of `BEGIN`/`ROLLBACK`
    /// (which would end the caller's transaction).
    pub in_transaction: bool,
}

/// Statements to run in order to explain safely. `cleanup` must run even
/// when `explain` fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainScript {
    pub setup: Vec<String>,
    pub explain: String,
    pub cleanup: Vec<String>,
}

const SAVEPOINT: &str = "tabula_explain";

fn explain_statement(sql: &str, kind: DriverKind, analyze: bool) -> String {
    match kind {
        DriverKind::Postgres if analyze => format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"),
        DriverKind::Postgres => format!("EXPLAIN (FORMAT JSON) {sql}"),
        DriverKind::MySql => format!("EXPLAIN FORMAT=JSON {sql}"),
        DriverKind::Sqlite => format!("EXPLAIN QUERY PLAN {sql}"),
    }
}

/// A single EXPLAIN statement for `sql`.
///
/// With `analyze` on PostgreSQL the statement is executed, so this refuses
/// (with [`Error::Unsupported`]) any statement that [`may_modify_data`]; use
/// [`run_explain`] / [`explain_script`] to analyze those inside a rolled-back
/// transaction. Without `analyze` (and on MySQL / SQLite) nothing executes.
pub fn explain_sql(sql: &str, kind: DriverKind, analyze: bool) -> CoreResult<String> {
    if analyze && kind == DriverKind::Postgres && may_modify_data(sql) {
        return Err(Error::Unsupported(
            "EXPLAIN ANALYZE would execute this data-modifying statement; \
             analyze it inside a rolled-back transaction instead"
                .into(),
        ));
    }
    Ok(explain_statement(sql, kind, analyze))
}

/// The statements that explain `sql` without leaving any change behind:
/// PostgreSQL `ANALYZE` always runs inside a transaction (or savepoint) that
/// is rolled back, whatever the statement is.
pub fn explain_script(sql: &str, kind: DriverKind, options: ExplainOptions) -> ExplainScript {
    let analyze = options.analyze && kind == DriverKind::Postgres;
    let explain = explain_statement(sql, kind, analyze);
    let (setup, cleanup) = match (analyze, options.in_transaction) {
        (false, _) => (Vec::new(), Vec::new()),
        (true, false) => (vec!["BEGIN".to_string()], vec!["ROLLBACK".to_string()]),
        (true, true) => (
            vec![format!("SAVEPOINT {SAVEPOINT}")],
            vec![
                format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"),
                format!("RELEASE SAVEPOINT {SAVEPOINT}"),
            ],
        ),
    };
    ExplainScript {
        setup,
        explain,
        cleanup,
    }
}

/// Explain `sql` on `conn` and parse the plan. Analyzing (PostgreSQL) runs
/// inside a transaction or savepoint that is always rolled back, so even a
/// `DELETE` leaves the data untouched. See [`ExplainOptions`].
pub async fn run_explain(
    conn: &dyn Connection,
    sql: &str,
    options: ExplainOptions,
) -> CoreResult<PlanNode> {
    let kind = conn.kind();
    let script = explain_script(sql, kind, options);
    for stmt in &script.setup {
        collect_rows(conn, stmt).await?;
    }
    let result = collect_rows(conn, &script.explain).await;
    let mut cleanup_error = None;
    for stmt in &script.cleanup {
        if let Err(e) = collect_rows(conn, stmt).await {
            cleanup_error.get_or_insert(e);
        }
    }
    let rows = result?;
    if let Some(e) = cleanup_error {
        return Err(e);
    }
    let text = |v: &Value| match v {
        Value::Text(s) | Value::Json(s) => s.clone(),
        other => other.display().into_owned(),
    };
    let first = || {
        rows.first()
            .and_then(|r| r.first())
            .map(text)
            .ok_or_else(|| Error::Query(tabula_core::QueryError::new("EXPLAIN returned no rows")))
    };
    let parse_err = |e: String| Error::Query(tabula_core::QueryError::new(e));
    match kind {
        DriverKind::Postgres => parse_postgres_explain_json(&first()?).map_err(parse_err),
        DriverKind::MySql => parse_mysql_explain_json(&first()?).map_err(parse_err),
        DriverKind::Sqlite => {
            let int = |v: Option<&Value>| match v {
                Some(Value::Int(i)) => *i,
                _ => 0,
            };
            let tuples: Vec<(i64, i64, String)> = rows
                .iter()
                .map(|r| {
                    (
                        int(r.first()),
                        int(r.get(1)),
                        r.get(3).map(text).unwrap_or_default(),
                    )
                })
                .collect();
            Ok(parse_sqlite_explain_rows(&tuples))
        }
    }
}

async fn collect_rows(conn: &dyn Connection, sql: &str) -> CoreResult<Vec<Vec<Value>>> {
    let mut stream = conn.execute(sql, 1000).await?;
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(batch) = event? {
            rows.extend(batch);
        }
    }
    Ok(rows)
}

/// Whether `sql` may change data or schema when executed. Conservative: only
/// `SELECT` / `VALUES` / `TABLE` / `WITH` / `SHOW` statements without any
/// `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `INTO` (as in `SELECT INTO`),
/// `COPY` or `CALL` keyword outside strings, comments and quoted names count
/// as read-only (`SELECT ... FOR UPDATE` is therefore "modifying"). Functions
/// with side effects cannot be seen from the text.
pub fn may_modify_data(sql: &str) -> bool {
    let words = keywords(sql);
    let Some(first) = words.first() else {
        return false;
    };
    if !["SELECT", "VALUES", "TABLE", "WITH", "SHOW"].contains(&first.as_str()) {
        return true;
    }
    words.iter().any(|w| {
        [
            "INSERT", "UPDATE", "DELETE", "MERGE", "INTO", "COPY", "CALL", "TRUNCATE",
        ]
        .contains(&w.as_str())
    })
}

/// Upper-cased bare words of `sql`, skipping comments, strings (including
/// PostgreSQL dollar quoting) and quoted identifiers.
fn keywords(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' || c == '"' || c == '`' {
            // Backslash escapes only in PostgreSQL E'...' strings.
            let escapes = c == '\''
                && i > 0
                && matches!(chars[i - 1], 'E' | 'e')
                && !chars
                    .get(i.wrapping_sub(2))
                    .is_some_and(|p| p.is_alphanumeric() || *p == '_');
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && escapes {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if c == '$' {
            // $tag$ ... $tag$
            let start = i;
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if chars.get(j) == Some(&'$') {
                let tag: String = chars[start..=j].iter().collect();
                let rest: String = chars[j + 1..].iter().collect();
                i = match rest.find(&tag) {
                    Some(end) => j + 1 + rest[..end].chars().count() + tag.chars().count(),
                    None => chars.len(),
                };
            } else {
                i = j;
            }
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            words.push(chars[start..i].iter().collect::<String>().to_uppercase());
        } else {
            i += 1;
        }
    }
    words
}

// ----- PostgreSQL ---------------------------------------------------------------

pub fn parse_postgres_explain_json(json_str: &str) -> Result<PlanNode, String> {
    let val: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid PG EXPLAIN JSON: {e}"))?;
    let plan = val
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("Plan"))
        .ok_or_else(|| "Missing 'Plan' in PG EXPLAIN JSON".to_string())?;
    Ok(parse_pg_node(plan))
}

fn parse_pg_node(val: &serde_json::Value) -> PlanNode {
    let s = |k: &str| val.get(k).and_then(|v| v.as_str());
    let mut node = PlanNode::new(s("Node Type").unwrap_or("Unknown"));
    node.relation = s("Relation Name").map(str::to_owned);
    node.cost = val.get("Total Cost").and_then(|v| v.as_f64());
    node.rows = val
        .get("Actual Rows")
        .or_else(|| val.get("Plan Rows"))
        .and_then(|v| v.as_f64());
    node.time_ms = val.get("Actual Total Time").and_then(|v| v.as_f64());
    let details: Vec<String> = [
        "Join Type",
        "Strategy",
        "Index Name",
        "Hash Cond",
        "Index Cond",
        "Filter",
        "Subplan Name",
    ]
    .iter()
    .filter_map(|k| s(k).map(|v| format!("{k}: {v}")))
    .chain(val.get("Sort Key").and_then(|v| v.as_array()).map(|keys| {
        let keys: Vec<&str> = keys.iter().filter_map(|k| k.as_str()).collect();
        format!("Sort Key: {}", keys.join(", "))
    }))
    .collect();
    node.detail = (!details.is_empty()).then(|| details.join("; "));
    node.children = val
        .get("Plans")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(parse_pg_node).collect())
        .unwrap_or_default();
    node
}

// ----- MySQL --------------------------------------------------------------------

/// Parse `EXPLAIN FORMAT=JSON` output: the classic format (`query_block`,
/// every nested operation — `nested_loop`, `ordering_operation`,
/// `grouping_operation`, `duplicates_removal`, `union_result`, `windowing`,
/// materialized and attached subqueries... — becomes a node) and the
/// `explain_json_format_version=2` format (`operation` / `inputs`).
pub fn parse_mysql_explain_json(json_str: &str) -> Result<PlanNode, String> {
    let val: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid MySQL EXPLAIN JSON: {e}"))?;
    if let Some(qb) = val.get("query_block") {
        return Ok(mysql_block(qb));
    }
    if val.get("operation").is_some() {
        return Ok(mysql_v2_node(&val));
    }
    Err("Missing 'query_block' in MySQL EXPLAIN JSON".to_string())
}

fn number(v: Option<&serde_json::Value>) -> Option<f64> {
    v.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
}

fn cost_of(val: &serde_json::Value, key: &str) -> Option<f64> {
    number(val.get("cost_info").and_then(|c| c.get(key)))
}

fn flags(val: &serde_json::Value) -> Option<String> {
    let set: Vec<&str> = ["using_filesort", "using_temporary_table"]
        .into_iter()
        .filter(|k| val.get(*k).and_then(|v| v.as_bool()) == Some(true))
        .collect();
    (!set.is_empty()).then(|| set.join(", "))
}

fn mysql_block(qb: &serde_json::Value) -> PlanNode {
    let mut node = PlanNode::new(match qb.get("select_id").and_then(|v| v.as_i64()) {
        Some(id) => format!("Query Block #{id}"),
        None => "Query Block".to_string(),
    });
    node.cost = cost_of(qb, "query_cost");
    node.detail = qb
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    node.children = mysql_children(qb);
    node
}

/// Child nodes found in the members of a classic-format object.
fn mysql_children(val: &serde_json::Value) -> Vec<PlanNode> {
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, v) in obj {
        let op = |name: &str, cost_key: &str| {
            let mut n = PlanNode::new(name);
            n.cost = cost_of(v, cost_key);
            n.detail = flags(v);
            n.children = mysql_children(v);
            n
        };
        match key.as_str() {
            "query_block" => out.push(mysql_block(v)),
            "table" => out.push(mysql_table(v)),
            "nested_loop" => {
                let mut n = PlanNode::new("Nested Loop");
                n.children = v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(mysql_children)
                    .collect();
                out.push(n);
            }
            "ordering_operation" => out.push(op("Sort", "sort_cost")),
            "grouping_operation" => out.push(op("Group", "sort_cost")),
            "duplicates_removal" => out.push(op("Duplicates Removal", "sort_cost")),
            "windowing" => out.push(op("Window", "sort_cost")),
            "buffer_result" => out.push(op("Buffer Result", "sort_cost")),
            "materialized_from_subquery" => out.push(op("Materialize", "query_cost")),
            "union_result" => {
                let mut n = op("Union Result", "query_cost");
                n.relation = v
                    .get("table_name")
                    .and_then(|t| t.as_str())
                    .map(str::to_owned);
                out.push(n);
            }
            k if k.ends_with("_subqueries") => {
                for item in v.as_array().into_iter().flatten() {
                    let mut n = PlanNode::new("Subquery");
                    n.detail = Some(k.trim_end_matches("_subqueries").replace('_', " "));
                    n.children = mysql_children(item);
                    out.push(n);
                }
            }
            // Anything else that holds objects (query_specifications,
            // unknown future wrappers): walk it so no node is dropped.
            _ if v.is_array() => {
                out.extend(v.as_array().into_iter().flatten().flat_map(mysql_children));
            }
            _ if v.is_object() => out.extend(mysql_children(v)),
            _ => {}
        }
    }
    out
}

fn mysql_table(tbl: &serde_json::Value) -> PlanNode {
    let s = |k: &str| tbl.get(k).and_then(|v| v.as_str());
    let access_type = s("access_type").unwrap_or("scan");
    let mut node = PlanNode::new(format!("Table ({access_type})"));
    node.relation = s("table_name").map(str::to_owned);
    node.rows = number(tbl.get("rows_examined_per_scan"));
    node.cost = cost_of(tbl, "read_cost");
    let details: Vec<String> = [
        ("key", "key"),
        ("attached_condition", "condition"),
        ("message", "message"),
    ]
    .iter()
    .filter_map(|(k, label)| s(k).map(|v| format!("{label}: {v}")))
    .collect();
    node.detail = (!details.is_empty()).then(|| details.join("; "));
    node.children = mysql_children(tbl);
    node
}

/// `explain_json_format_version=2`: every node has `operation` and its
/// children in `inputs` (plus subquery lists).
fn mysql_v2_node(val: &serde_json::Value) -> PlanNode {
    let s = |k: &str| val.get(k).and_then(|v| v.as_str());
    let mut node = PlanNode::new(s("operation").unwrap_or("Unknown"));
    node.relation = s("table_name").map(str::to_owned);
    node.cost = number(val.get("estimated_total_cost"));
    node.rows = number(val.get("actual_rows").or_else(|| val.get("estimated_rows")));
    node.time_ms = number(val.get("actual_last_row_ms"));
    node.detail = s("access_type").map(str::to_owned);
    if let Some(obj) = val.as_object() {
        for v in obj.values() {
            for item in v.as_array().into_iter().flatten() {
                if item.get("operation").is_some() {
                    node.children.push(mysql_v2_node(item));
                }
            }
        }
    }
    node
}

// ----- SQLite -------------------------------------------------------------------

/// Parse SQLite `EXPLAIN QUERY PLAN` rows `(id, parent, detail)` into the
/// tree they describe: a row is a child of the row whose `id` is its
/// `parent` (0 = top level), in output order. Rows whose parent is unknown
/// are attached to the top level rather than dropped.
pub fn parse_sqlite_explain_rows(rows: &[(i64, i64, String)]) -> PlanNode {
    use std::collections::HashMap;
    let mut children_of: HashMap<i64, Vec<usize>> = HashMap::new();
    let known: std::collections::HashSet<i64> = rows.iter().map(|r| r.0).collect();
    for (ix, (id, parent, _)) in rows.iter().enumerate() {
        let parent = if *parent != *id && known.contains(parent) {
            *parent
        } else {
            0
        };
        children_of.entry(parent).or_default().push(ix);
    }
    fn build(
        ix: usize,
        rows: &[(i64, i64, String)],
        children_of: &HashMap<i64, Vec<usize>>,
        depth: usize,
    ) -> PlanNode {
        let (id, _, detail) = &rows[ix];
        let mut node = PlanNode::new(detail.clone());
        node.detail = Some(detail.clone());
        node.relation = sqlite_relation(detail);
        // `depth` guards against cycles in malformed input.
        if depth < 64 && *id != 0 {
            node.children = children_of
                .get(id)
                .into_iter()
                .flatten()
                .map(|&c| build(c, rows, children_of, depth + 1))
                .collect();
        }
        node
    }
    let mut root = PlanNode::new("SQLite Query Plan");
    root.children = children_of
        .get(&0)
        .into_iter()
        .flatten()
        .map(|&ix| build(ix, rows, &children_of, 0))
        .collect();
    root
}

/// Table of a `SCAN t` / `SEARCH t USING ...` line.
fn sqlite_relation(detail: &str) -> Option<String> {
    let mut words = detail.split_whitespace();
    match words.next()? {
        "SCAN" | "SEARCH" => {
            let w = words.next()?;
            let w = if w == "TABLE" { words.next()? } else { w };
            Some(w.to_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/data/explain/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn sqlite_rows(name: &str) -> Vec<(i64, i64, String)> {
        fixture(name)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let mut parts = l.splitn(4, '|');
                let id = parts.next().unwrap().parse().unwrap();
                let parent = parts.next().unwrap().parse().unwrap();
                let _notused = parts.next();
                (id, parent, parts.next().unwrap().to_string())
            })
            .collect()
    }

    /// `op` names of the tree, indented by depth.
    fn outline(n: &PlanNode) -> String {
        fn walk(n: &PlanNode, depth: usize, out: &mut String) {
            out.push_str(&"  ".repeat(depth));
            out.push_str(&n.op);
            if let Some(r) = &n.relation {
                out.push_str(&format!(" [{r}]"));
            }
            out.push('\n');
            for c in &n.children {
                walk(c, depth + 1, out);
            }
        }
        let mut s = String::new();
        walk(n, 0, &mut s);
        s
    }

    #[test]
    fn parses_pg_and_mysql_plans() {
        let pg_json = r#"[{"Plan":{"Node Type":"Hash Join","Total Cost":42.5,"Plan Rows":100,"Plans":[{"Node Type":"Seq Scan","Relation Name":"users","Total Cost":12.0,"Plan Rows":50}]}}]"#;
        let pg = parse_postgres_explain_json(pg_json).unwrap();
        assert_eq!(pg.op, "Hash Join");
        assert_eq!(pg.children.len(), 1);
        assert_eq!(pg.max_cost(), 42.5);

        let my_json = r#"{"query_block":{"cost_info":{"query_cost":"15.20"},"nested_loop":[{"table":{"table_name":"users","access_type":"ALL","rows_examined_per_scan":10}}]}}"#;
        let my = parse_mysql_explain_json(my_json).unwrap();
        assert_eq!(my.cost, Some(15.2));
        assert_eq!(my.relations(), ["users"]);
    }

    #[test]
    fn real_postgres_plans() {
        let plan = parse_postgres_explain_json(&fixture("pg_select.json")).unwrap();
        assert_eq!(plan.op, "Sort");
        assert!(plan.time_ms.is_none());
        let rels = plan.relations();
        assert_eq!(
            rels.iter().filter(|r| **r == "tdrv_cap_e2").count(),
            2,
            "{rels:?}"
        );
        assert!(rels.contains(&"tdrv_cap_e1"), "{rels:?}");
        assert!(plan.node_count() >= 6, "{}", outline(&plan));

        let analyzed = parse_postgres_explain_json(&fixture("pg_select_analyze.json")).unwrap();
        assert!(analyzed.time_ms.is_some());
        assert_eq!(analyzed.relations().len(), rels.len());
        assert!(analyzed.children[0].time_ms.is_some());
    }

    #[test]
    fn real_mysql_plans_keep_every_node() {
        let order = parse_mysql_explain_json(&fixture("mysql_order.json")).unwrap();
        assert_eq!(
            outline(&order),
            "Query Block #1\n  Sort\n    Table (ALL) [tdrv_cap_e1]\n"
        );
        assert_eq!(order.children[0].detail.as_deref(), Some("using_filesort"));
        assert_eq!(order.children[0].cost, Some(3.0));

        let group = parse_mysql_explain_json(&fixture("mysql_group_order.json")).unwrap();
        assert_eq!(group.relations(), ["tdrv_cap_e1"], "{}", outline(&group));
        assert!(outline(&group).contains("Sort\n"), "{}", outline(&group));
        assert!(outline(&group).contains("Group\n"), "{}", outline(&group));

        let union = parse_mysql_explain_json(&fixture("mysql_union.json")).unwrap();
        assert_eq!(
            outline(&union),
            "Query Block\n  Union Result [<union1,2>]\n    Query Block #1\n      Table (index) [tdrv_cap_e1]\n    Query Block #2\n      Table (index) [tdrv_cap_e2]\n"
        );

        let join = parse_mysql_explain_json(&fixture("mysql_join.json")).unwrap();
        assert_eq!(join.relations().len(), 2, "{}", outline(&join));
        assert!(outline(&join).contains("Nested Loop"));

        let sub = parse_mysql_explain_json(&fixture("mysql_subquery.json")).unwrap();
        assert_eq!(
            sub.relations(),
            ["tdrv_cap_e1", "tdrv_cap_e2"],
            "{}",
            outline(&sub)
        );
        assert!(outline(&sub).contains("Subquery"), "{}", outline(&sub));

        let derived = parse_mysql_explain_json(&fixture("mysql_derived.json")).unwrap();
        let rels = derived.relations();
        assert!(
            rels.contains(&"b") && rels.contains(&"d") && rels.contains(&"tdrv_cap_e1"),
            "{}",
            outline(&derived)
        );
        assert!(outline(&derived).contains("Materialize"));

        let semi = parse_mysql_explain_json(&fixture("mysql_distinct_semijoin.json")).unwrap();
        let o = outline(&semi);
        assert!(o.contains("Duplicates Removal"), "{o}");
        let rels = semi.relations();
        assert!(
            rels.contains(&"a") && rels.contains(&"tdrv_cap_e2") && rels.contains(&"<subquery2>"),
            "{o}"
        );
    }

    #[test]
    fn mysql_json_format_version_2() {
        let plan = parse_mysql_explain_json(&fixture("mysql_v2_join_group.json")).unwrap();
        assert_eq!(plan.op, "Sort: count(*)");
        assert_eq!(
            plan.relations(),
            ["<temporary>", "tdrv_cap_e2", "tdrv_cap_e1"],
            "{}",
            outline(&plan)
        );
        assert_eq!(plan.node_count(), 7, "{}", outline(&plan));
    }

    #[test]
    fn sqlite_plans_are_trees() {
        let plan = parse_sqlite_explain_rows(&sqlite_rows("sqlite_union_subquery.txt"));
        assert_eq!(
            outline(&plan),
            "SQLite Query Plan\n\
             \x20 MERGE (UNION)\n\
             \x20   LEFT\n\
             \x20     SCAN t1 [t1]\n\
             \x20     LIST SUBQUERY 2\n\
             \x20       SEARCH t2 USING INTEGER PRIMARY KEY (rowid=?) [t2]\n\
             \x20       USING ROWID SEARCH ON TABLE t1 FOR IN-OPERATOR\n\
             \x20   RIGHT\n\
             \x20     SCAN t2 [t2]\n"
        );
        let flat = parse_sqlite_explain_rows(&sqlite_rows("sqlite_join_group.txt"));
        assert_eq!(flat.children.len(), 3);
        assert!(flat.children.iter().all(|c| c.children.is_empty()));
        // Unknown parents and self references neither vanish nor loop.
        let odd = parse_sqlite_explain_rows(&[(3, 99, "A".into()), (4, 4, "B".into())]);
        assert_eq!(odd.node_count(), 3);
    }

    #[test]
    fn analyze_is_refused_or_rolled_back_for_writes() {
        for sql in [
            "DELETE FROM t",
            "  insert into t values (1)",
            "UPDATE t SET a = 1",
            "MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT * INTO new_t FROM t",
            "CREATE TABLE x AS SELECT 1",
            "SELECT * FROM t FOR UPDATE",
            "/* hi */ -- x\n delete from t",
            r"SELECT 'a\' FROM t; DELETE FROM t",
        ] {
            assert!(may_modify_data(sql), "{sql}");
            assert!(
                explain_sql(sql, DriverKind::Postgres, true).is_err(),
                "{sql}"
            );
            // Without ANALYZE nothing runs: always allowed.
            assert!(explain_sql(sql, DriverKind::Postgres, false).is_ok());
        }
        for sql in [
            "SELECT 'DELETE FROM t', \"update\" FROM t -- insert\n",
            "with x as (select 1) select * from x",
            "SELECT $$ DELETE $$, $tag$ insert $tag$",
            r"SELECT E'it\'s DELETE', 'a\' FROM t",
            "VALUES (1)",
        ] {
            assert!(!may_modify_data(sql), "{sql}");
            assert_eq!(
                explain_sql(sql, DriverKind::Postgres, true).unwrap(),
                format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")
            );
        }
        // MySQL / SQLite explain never executes: analyze is ignored.
        assert_eq!(
            explain_sql("DELETE FROM t", DriverKind::MySql, true).unwrap(),
            "EXPLAIN FORMAT=JSON DELETE FROM t"
        );

        let s = explain_script(
            "DELETE FROM t",
            DriverKind::Postgres,
            ExplainOptions {
                analyze: true,
                in_transaction: false,
            },
        );
        assert_eq!(s.setup, ["BEGIN"]);
        assert_eq!(s.cleanup, ["ROLLBACK"]);
        let s = explain_script(
            "SELECT 1",
            DriverKind::Postgres,
            ExplainOptions {
                analyze: true,
                in_transaction: true,
            },
        );
        assert_eq!(s.setup, ["SAVEPOINT tabula_explain"]);
        assert_eq!(
            s.cleanup,
            [
                "ROLLBACK TO SAVEPOINT tabula_explain",
                "RELEASE SAVEPOINT tabula_explain"
            ]
        );
        let s = explain_script(
            "DELETE FROM t",
            DriverKind::Sqlite,
            ExplainOptions::default(),
        );
        assert!(s.setup.is_empty() && s.cleanup.is_empty());
        assert_eq!(s.explain, "EXPLAIN QUERY PLAN DELETE FROM t");
    }
}
