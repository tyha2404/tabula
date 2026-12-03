//! Normalized query execution plan representation across PostgreSQL, MySQL, and SQLite.

use tabula_core::DriverKind;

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
    /// Return the maximum cost in this subtree (used to highlight the most expensive node).
    pub fn max_cost(&self) -> f64 {
        let mut m = self.cost.unwrap_or(0.0);
        for c in &self.children {
            m = m.max(c.max_cost());
        }
        m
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

pub fn explain_sql(sql: &str, kind: DriverKind, analyze: bool) -> String {
    match kind {
        DriverKind::Postgres => {
            if analyze {
                format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")
            } else {
                format!("EXPLAIN (FORMAT JSON) {sql}")
            }
        }
        DriverKind::MySql => format!("EXPLAIN FORMAT=JSON {sql}"),
        DriverKind::Sqlite => format!("EXPLAIN QUERY PLAN {sql}"),
    }
}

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
    let op = val
        .get("Node Type")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();
    let relation = val
        .get("Relation Name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let cost = val.get("Total Cost").and_then(|v| v.as_f64());
    let rows = val
        .get("Actual Rows")
        .or_else(|| val.get("Plan Rows"))
        .and_then(|v| v.as_f64());
    let time_ms = val.get("Actual Total Time").and_then(|v| v.as_f64());
    let children = val
        .get("Plans")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(parse_pg_node).collect())
        .unwrap_or_default();

    PlanNode {
        op,
        relation,
        cost,
        rows,
        time_ms,
        detail: None,
        children,
    }
}

pub fn parse_mysql_explain_json(json_str: &str) -> Result<PlanNode, String> {
    let val: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid MySQL EXPLAIN JSON: {e}"))?;
    let qb = val
        .get("query_block")
        .ok_or_else(|| "Missing 'query_block' in MySQL EXPLAIN JSON".to_string())?;
    Ok(parse_mysql_block(qb))
}

fn parse_mysql_block(val: &serde_json::Value) -> PlanNode {
    let cost = val
        .get("cost_info")
        .and_then(|c| c.get("query_cost"))
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| v.as_f64())
        });

    let mut children = Vec::new();
    if let Some(nl) = val.get("nested_loop").and_then(|v| v.as_array()) {
        for item in nl {
            if let Some(tbl) = item.get("table") {
                children.push(parse_mysql_table(tbl));
            }
        }
    } else if let Some(tbl) = val.get("table") {
        children.push(parse_mysql_table(tbl));
    }

    PlanNode {
        op: "Query Block".to_string(),
        relation: None,
        cost,
        rows: None,
        time_ms: None,
        detail: None,
        children,
    }
}

fn parse_mysql_table(tbl: &serde_json::Value) -> PlanNode {
    let relation = tbl
        .get("table_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let access_type = tbl
        .get("access_type")
        .and_then(|v| v.as_str())
        .unwrap_or("scan");
    let rows = tbl.get("rows_examined_per_scan").and_then(|v| v.as_f64());
    let cost = tbl
        .get("cost_info")
        .and_then(|c| c.get("read_cost"))
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| v.as_f64())
        });

    PlanNode {
        op: format!("Table ({access_type})"),
        relation,
        cost,
        rows,
        time_ms: None,
        detail: None,
        children: Vec::new(),
    }
}

/// Parse SQLite `EXPLAIN QUERY PLAN` rows `(id, parent, notused, detail)`.
pub fn parse_sqlite_explain_rows(rows: &[(i64, i64, String)]) -> PlanNode {
    let children: Vec<PlanNode> = rows
        .iter()
        .map(|(_, _, detail)| PlanNode {
            op: detail.clone(),
            relation: None,
            cost: None,
            rows: None,
            time_ms: None,
            detail: Some(detail.clone()),
            children: Vec::new(),
        })
        .collect();

    PlanNode {
        op: "SQLite Query Plan".to_string(),
        relation: None,
        cost: None,
        rows: None,
        time_ms: None,
        detail: None,
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pg_and_mysql_plans() {
        let pg_json = r#"[{"Plan":{"Node Type":"Hash Join","Total Cost":42.5,"Plan Rows":100,"Plans":[{"Node Type":"Seq Scan","Relation Name":"users","Total Cost":12.0,"Plan Rows":50}]}}]"#;
        let pg = parse_postgres_explain_json(pg_json).unwrap();
        assert_eq!(pg.op, "Hash Join");
        assert_eq!(pg.children.len(), 1);
        assert_eq!(pg.max_cost(), 42.5);

        let my_json = r#"{"query_block":{"cost_info":{"query_cost":"15.20"},"nested_loop":[{"table":{"table_name":"users","access_type":"ALL","rows_examined_per_scan":10}}]}}"#;
        let my = parse_mysql_explain_json(my_json).unwrap();
        assert_eq!(my.children.len(), 1);
        assert_eq!(my.children[0].relation.as_deref(), Some("users"));
    }
}
