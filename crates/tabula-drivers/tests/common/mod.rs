//! Helpers shared by the driver integration tests.
#![allow(dead_code)]

use std::sync::Arc;

use futures::StreamExt;
use tabula_core::{Connection, ConnectionConfig, DriverKind, Error, QueryEvent, Value};

/// Connect using the URL in `env_var`, or return `None` (test skipped).
pub async fn connect_env(env_var: &str) -> Option<Arc<dyn Connection>> {
    let Ok(url) = std::env::var(env_var) else {
        eprintln!("{env_var} not set; skipping integration test");
        return None;
    };
    Some(connect_url(&url).await.expect("connect to test database"))
}

pub async fn connect_url(url: &str) -> Result<Arc<dyn Connection>, Error> {
    connect(&ConnectionConfig::from_url(url).expect("valid URL")).await
}

pub async fn connect(config: &ConnectionConfig) -> Result<Arc<dyn Connection>, Error> {
    let driver = tabula_drivers::driver_for(config.kind).expect("driver compiled in");
    driver.connect(config).await
}

/// Run a statement and collect every event.
pub async fn run(conn: &dyn Connection, sql: &str, batch: usize) -> Result<Vec<QueryEvent>, Error> {
    let mut stream = conn.execute(sql, batch).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

pub fn rows(events: &[QueryEvent]) -> Vec<Vec<Value>> {
    events
        .iter()
        .filter_map(|e| match e {
            QueryEvent::Rows(r) => Some(r.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

pub fn batch_sizes(events: &[QueryEvent]) -> Vec<usize> {
    events
        .iter()
        .filter_map(|e| match e {
            QueryEvent::Rows(r) => Some(r.len()),
            _ => None,
        })
        .collect()
}

pub fn rows_affected(events: &[QueryEvent]) -> Option<u64> {
    match events.last() {
        Some(QueryEvent::Done { rows_affected, .. }) => *rows_affected,
        other => panic!("expected Done last, got {other:?}"),
    }
}

/// Single scalar from the first row.
pub async fn scalar(conn: &dyn Connection, sql: &str) -> Value {
    rows(&run(conn, sql, 10).await.unwrap())[0][0].clone()
}

/// Changes made inside an explicit transaction disappear on ROLLBACK and
/// persist on COMMIT; the table must exist with one integer column.
pub async fn check_transactions(conn: &dyn Connection, table: &str) {
    let count = format!("SELECT COUNT(*) FROM {table}");
    let before = scalar(conn, &count).await;

    run(conn, conn.begin_statement(), 10).await.unwrap();
    run(conn, &format!("INSERT INTO {table} VALUES (42)"), 10)
        .await
        .unwrap();
    run(conn, "ROLLBACK", 10).await.unwrap();
    assert_eq!(
        scalar(conn, &count).await,
        before,
        "rollback must undo the insert"
    );

    run(conn, conn.begin_statement(), 10).await.unwrap();
    run(conn, &format!("INSERT INTO {table} VALUES (43)"), 10)
        .await
        .unwrap();
    run(conn, "COMMIT", 10).await.unwrap();
    assert_ne!(
        scalar(conn, &count).await,
        before,
        "commit must keep the insert"
    );
}

/// `list_columns` / `current_schema`: types, nullability, primary keys, views.
pub async fn check_columns(conn: &dyn Connection, prefix: &str) {
    let table = format!("{prefix}_cols");
    let view = format!("{prefix}_cols_v");
    run(conn, &format!("DROP VIEW IF EXISTS {view}"), 10)
        .await
        .unwrap();
    run(conn, &format!("DROP TABLE IF EXISTS {table}"), 10)
        .await
        .unwrap();
    run(
        conn,
        &format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(40) NOT NULL, note TEXT)"
        ),
        10,
    )
    .await
    .unwrap();
    run(
        conn,
        &format!("CREATE VIEW {view} AS SELECT id, name FROM {table}"),
        10,
    )
    .await
    .unwrap();

    let schema = conn
        .current_schema()
        .await
        .unwrap()
        .expect("a current schema");
    let columns = conn.list_columns(&schema).await.unwrap();
    let of = |t: &str| -> Vec<(String, String, bool, bool)> {
        columns
            .iter()
            .filter(|c| c.table == t)
            .map(|c| {
                (
                    c.name.clone(),
                    c.type_name.to_lowercase(),
                    c.nullable,
                    c.primary_key,
                )
            })
            .collect()
    };
    let cols = of(&table);
    let names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(names, ["id", "name", "note"], "{cols:?}");
    assert!(
        cols[0].3 && !cols[1].3 && !cols[2].3,
        "primary key: {cols:?}"
    );
    assert!(!cols[1].2 && cols[2].2, "nullability: {cols:?}");
    assert!(cols[1].1.contains("40"), "type with length: {cols:?}");
    let view_cols: Vec<String> = of(&view).into_iter().map(|c| c.0).collect();
    assert_eq!(view_cols, ["id", "name"]);

    run(conn, &format!("DROP VIEW {view}"), 10).await.unwrap();
    run(conn, &format!("DROP TABLE {table}"), 10).await.unwrap();
}

/// Run a statement with bind parameters and collect every event.
pub async fn run_params(
    conn: &dyn Connection,
    sql: &str,
    params: &[Value],
) -> Result<Vec<QueryEvent>, Error> {
    let mut stream = conn.execute_with_params(sql, params, 100).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

/// Placeholder `n` (1-based) in the connection's dialect.
pub fn ph(conn: &dyn Connection, n: usize) -> String {
    match conn.kind() {
        DriverKind::Postgres => format!("${n}"),
        _ => "?".to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    matches!(v, Value::Bool(true) | Value::Int(1))
}

/// `execute_with_params`: typed binding of every [`Value`] variant, values
/// that look like SQL are just data, wrong parameter counts are errors that
/// leave the connection usable.
pub async fn check_params(conn: &dyn Connection, prefix: &str) {
    let table = format!("{prefix}_params");
    let (blob, boolean) = match conn.kind() {
        DriverKind::Postgres => ("BYTEA", "BOOLEAN"),
        _ => ("BLOB", "BOOLEAN"),
    };
    run(conn, &format!("DROP TABLE IF EXISTS {table}"), 10)
        .await
        .unwrap();
    run(
        conn,
        &format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(40), \
             score DECIMAL(6,2), data {blob}, flag {boolean}, ratio DOUBLE PRECISION)"
        ),
        10,
    )
    .await
    .unwrap();

    let p = |n| ph(conn, n);
    let insert = format!(
        "INSERT INTO {table} (id, name, score, data, flag, ratio) VALUES ({}, {}, {}, {}, {}, {})",
        p(1),
        p(2),
        p(3),
        p(4),
        p(5),
        p(6)
    );
    let evil = "O'Brien'); DROP TABLE users; --";
    let events = run_params(
        conn,
        &insert,
        &[
            Value::Int(1),
            Value::Text(evil.into()),
            Value::Decimal("12.50".into()),
            Value::Bytes(vec![0, 1, 0xff]),
            Value::Bool(true),
            Value::Float(1.25),
        ],
    )
    .await
    .unwrap();
    assert_eq!(rows_affected(&events), Some(1));
    let events = run_params(
        conn,
        &insert,
        &[
            Value::Int(2),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Bool(false),
            Value::Float(-0.5),
        ],
    )
    .await
    .unwrap();
    assert_eq!(rows_affected(&events), Some(1));

    let select = format!(
        "SELECT id, name, score, data, flag, ratio FROM {table} WHERE name = {}",
        p(1)
    );
    let found = rows(
        &run_params(conn, &select, &[Value::Text(evil.into())])
            .await
            .unwrap(),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    let row = &found[0];
    assert_eq!(row[0], Value::Int(1));
    assert_eq!(row[1], Value::Text(evil.into()));
    assert!(
        ["12.50", "12.5"].contains(&row[2].display().as_ref()),
        "{row:?}"
    );
    assert_eq!(row[3], Value::Bytes(vec![0, 1, 0xff]));
    assert!(truthy(&row[4]), "{row:?}");
    assert_eq!(row[5], Value::Float(1.25));

    let by_id = format!("SELECT name, flag FROM {table} WHERE id = {}", p(1));
    let found = rows(&run_params(conn, &by_id, &[Value::Int(2)]).await.unwrap());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0][0], Value::Null);
    assert!(!truthy(&found[0][1]));

    // Mixed types bound in a plain SELECT.
    let p5 = format!("SELECT {}, {}, {}, {}, {}", p(1), p(2), p(3), p(4), p(5));
    let p5 = if conn.kind() == DriverKind::Postgres {
        "SELECT $1::text, $2::int8, $3::float8, $4::text, $5::bool".to_string()
    } else {
        p5
    };
    let got = rows(
        &run_params(
            conn,
            &p5,
            &[
                Value::Null,
                Value::Int(7),
                Value::Float(1.5),
                Value::Text("a'b".into()),
                Value::Bool(true),
            ],
        )
        .await
        .unwrap(),
    );
    assert_eq!(got[0][0], Value::Null);
    assert_eq!(got[0][1], Value::Int(7));
    assert_eq!(got[0][2], Value::Float(1.5));
    assert_eq!(got[0][3], Value::Text("a'b".into()));
    assert!(truthy(&got[0][4]), "{got:?}");

    // Too few / too many parameters: an error, and the connection still works.
    let two = format!("SELECT {}, {}", p(1), p(2));
    assert!(run_params(conn, &two, &[Value::Int(1)]).await.is_err());
    assert!(
        run_params(conn, &two, &[Value::Int(1), Value::Int(2), Value::Int(3)])
            .await
            .is_err()
    );
    assert!(
        run_params(conn, &by_id, &[Value::Unsupported("x".into())])
            .await
            .is_err()
    );
    assert_eq!(scalar(conn, "SELECT 1").await, Value::Int(1));

    run(conn, &format!("DROP TABLE {table}"), 10).await.unwrap();
}

/// `list_foreign_keys` with composite keys whose column order differs from
/// the table's, and `ColumnInfo::foreign_key` from `list_columns`.
pub async fn check_foreign_keys(conn: &dyn Connection, prefix: &str) {
    let parent = format!("{prefix}_fk_parent");
    let p2 = format!("{prefix}_fk_p2");
    let single = format!("{prefix}_fk_single");
    let child = format!("{prefix}_fk_child");
    for t in [&child, &parent, &p2, &single] {
        run(conn, &format!("DROP TABLE IF EXISTS {t}"), 10)
            .await
            .unwrap();
    }
    for sql in [
        format!("CREATE TABLE {parent} (a INTEGER, b INTEGER, PRIMARY KEY (a, b))"),
        format!("CREATE TABLE {p2} (x INTEGER, y INTEGER, PRIMARY KEY (x, y))"),
        format!("CREATE TABLE {single} (id INTEGER PRIMARY KEY)"),
        format!(
            "CREATE TABLE {child} (id INTEGER PRIMARY KEY, pa INTEGER, pb INTEGER, \
             qx INTEGER, qy INTEGER, sid INTEGER, \
             CONSTRAINT zz_fk FOREIGN KEY (pb, pa) REFERENCES {parent} (a, b), \
             CONSTRAINT aa_fk FOREIGN KEY (qx, qy) REFERENCES {p2} (x, y), \
             CONSTRAINT mm_fk FOREIGN KEY (sid) REFERENCES {single} (id))"
        ),
    ] {
        run(conn, &sql, 10).await.unwrap();
    }

    let schema = conn.current_schema().await.unwrap().expect("schema");
    let fks: Vec<_> = conn
        .list_foreign_keys(&schema)
        .await
        .unwrap()
        .into_iter()
        .filter(|f| f.source_table == child)
        .collect();
    // Each constraint's rows are contiguous, in key column order.
    let mut seen: Vec<&str> = Vec::new();
    for f in &fks {
        if seen.last() != Some(&f.constraint_name.as_str()) {
            assert!(
                !seen.contains(&f.constraint_name.as_str()),
                "constraint rows interleaved: {fks:#?}"
            );
            seen.push(&f.constraint_name);
        }
        assert_eq!(f.target_schema, schema);
    }
    let mut got: Vec<(String, String, String, String)> = fks
        .iter()
        .map(|f| {
            (
                f.constraint_name.clone(),
                f.source_column.clone(),
                f.target_table.clone(),
                f.target_column.clone(),
            )
        })
        .collect();
    got.sort_by(|a, b| a.0.cmp(&b.0)); // stable: keeps column order
    let s = |a: &str, b: &str, c: &str, d: &str| {
        (a.to_string(), b.to_string(), c.to_string(), d.to_string())
    };
    assert_eq!(
        got,
        [
            s("aa_fk", "qx", &p2, "x"),
            s("aa_fk", "qy", &p2, "y"),
            s("mm_fk", "sid", &single, "id"),
            s("zz_fk", "pb", &parent, "a"),
            s("zz_fk", "pa", &parent, "b"),
        ]
    );

    let columns = conn.list_columns(&schema).await.unwrap();
    let fk_of = |name: &str| {
        columns
            .iter()
            .find(|c| c.table == child && c.name == name)
            .unwrap_or_else(|| panic!("column {name}"))
            .foreign_key
            .clone()
            .map(|r| (r.target_table, r.target_column))
    };
    assert_eq!(fk_of("id"), None);
    assert_eq!(fk_of("pb"), Some((parent.clone(), "a".to_string())));
    assert_eq!(fk_of("pa"), Some((parent.clone(), "b".to_string())));
    assert_eq!(fk_of("qy"), Some((p2.clone(), "y".to_string())));
    assert_eq!(fk_of("sid"), Some((single.clone(), "id".to_string())));

    for t in [&child, &parent, &p2, &single] {
        run(conn, &format!("DROP TABLE {t}"), 10).await.unwrap();
    }
}
