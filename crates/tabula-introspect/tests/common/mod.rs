//! Helpers shared by the introspection integration tests.
#![allow(dead_code)]

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::{FutureExt as _, StreamExt as _};
use tabula_core::{Connection, ConnectionConfig, QueryEvent, Value};
use tabula_meta::{ConstraintKind, SchemaObjects, Table};
use tabula_sql::Dialect;

/// Connect using the URL in `env_var`, or return `None` (test skipped).
pub async fn connect_env(env_var: &str) -> Option<Arc<dyn Connection>> {
    let Ok(url) = std::env::var(env_var) else {
        eprintln!("{env_var} not set; skipping integration test");
        return None;
    };
    Some(connect_url(&url).await)
}

pub async fn connect_url(url: &str) -> Arc<dyn Connection> {
    let config = ConnectionConfig::from_url(url).expect("valid URL");
    tabula_drivers::connect(&config, None)
        .await
        .expect("connect to test database")
}

/// Run one statement and return its rows.
pub async fn try_exec(conn: &dyn Connection, sql: &str) -> tabula_core::Result<Vec<Vec<Value>>> {
    let mut stream = conn.execute(sql, 500).await?;
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(batch) = event? {
            rows.extend(batch);
        }
    }
    Ok(rows)
}

pub async fn exec(conn: &dyn Connection, sql: &str) -> Vec<Vec<Value>> {
    match try_exec(conn, sql).await {
        Ok(rows) => rows,
        Err(e) => panic!("statement failed: {e}\n--- SQL ---\n{sql}"),
    }
}

/// Run every statement of a script.
pub async fn exec_script(conn: &dyn Connection, dialect: Dialect, script: &str) {
    for stmt in tabula_sql::split(script, dialect) {
        exec(conn, &stmt.text).await;
    }
}

/// A short suffix that is unique enough for scratch object names.
pub fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}_{}", std::process::id() % 100_000, nanos % 1_000_000_000)
}

/// Run `body`, then `cleanup` even when `body` panics.
pub async fn with_cleanup<B, C>(body: B, cleanup: C)
where
    B: Future<Output = ()>,
    C: Future<Output = ()>,
{
    let result = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Tables ordered so that every foreign key target (other than the table
/// itself) comes first.
pub fn creation_order(tables: &[Table]) -> Vec<&Table> {
    let mut done: Vec<&Table> = Vec::new();
    while done.len() < tables.len() {
        let before = done.len();
        for t in tables {
            if done.iter().any(|d| d.name == t.name) {
                continue;
            }
            let ready = t.constraints.iter().all(|c| match &c.kind {
                ConstraintKind::ForeignKey { ref_table, .. } => {
                    *ref_table == t.name || done.iter().any(|d| d.name == *ref_table)
                }
                _ => true,
            });
            if ready {
                done.push(t);
            }
        }
        assert!(done.len() > before, "foreign key cycle between tables");
    }
    done
}

/// Re-create the tables and views of `model` in `target` with tabula-meta's
/// DDL generator, printing each statement that fails.
pub async fn recreate(
    conn: &dyn Connection,
    dialect: Dialect,
    model: &SchemaObjects,
    target: &str,
) {
    for t in creation_order(&model.tables) {
        let ddl = tabula_meta::generate_table_ddl(dialect, Some(target), t);
        exec_script(conn, dialect, &ddl).await;
    }
    for v in &model.views {
        let ddl = tabula_meta::generate_view_ddl(dialect, Some(target), v);
        exec_script(conn, dialect, &ddl).await;
    }
}

/// The parts of a schema the DDL generator re-creates (tables and views),
/// under a neutral schema name.
pub fn round_trip_part(model: &SchemaObjects) -> SchemaObjects {
    SchemaObjects {
        schema: String::new(),
        tables: model.tables.clone(),
        views: model.views.clone(),
        sequences: Vec::new(),
        routines: Vec::new(),
        triggers: Vec::new(),
    }
}

pub fn table<'a>(model: &'a SchemaObjects, name: &str) -> &'a Table {
    model
        .tables
        .iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("table {name} not introspected: {model:#?}"))
}
