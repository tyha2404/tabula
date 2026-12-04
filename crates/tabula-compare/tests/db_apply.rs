//! Apply generated DDL / DML to real databases.
//!
//! SQLite always runs (temporary file). PostgreSQL and MySQL run only when
//! `TABULA_TEST_PG_URL` / `TABULA_TEST_MYSQL_URL` are set (e.g.
//! `postgres://tabula:tabula@localhost:54329/tabula`); otherwise those tests return early.
//! All objects are prefixed `tmit_` and dropped at the end.

use std::sync::Arc;

use futures::StreamExt;
use tabula_compare::{SchemaChange, compare_schemas};
use tabula_core::{Connection, ConnectionConfig, DriverKind, QueryEvent, Value};
use tabula_meta::{
    Column, Constraint, ConstraintKind, Index, SchemaObjects, Table, View, diff_table,
    generate_dml_templates, generate_table_ddl, generate_view_ddl,
};
use tabula_sql::Dialect;

type Conn = Arc<dyn Connection>;

async fn query(c: &Conn, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    query_params(c, sql, &[]).await
}

async fn query_params(c: &Conn, sql: &str, p: &[Value]) -> Result<Vec<Vec<Value>>, String> {
    let res = if p.is_empty() {
        c.execute(sql, 1000).await
    } else {
        match c.execute_with_params(sql, p, 1000).await {
            // Some drivers have no bind support yet: inline the literals instead.
            Err(tabula_core::Error::Unsupported(_)) => {
                c.execute(&inline_params(sql, p), 1000).await
            }
            other => other,
        }
    };
    let mut s = res.map_err(|e| format!("{sql}\n  => {e}"))?;
    let mut out = vec![];
    while let Some(ev) = s.next().await {
        if let QueryEvent::Rows(r) = ev.map_err(|e| format!("{sql}\n  => {e}"))? {
            out.extend(r);
        }
    }
    Ok(out)
}

/// Replace `$n` / `?` placeholders with SQL literals (test values only: ints and text).
fn inline_params(sql: &str, p: &[Value]) -> String {
    let lit = |v: &Value| match v {
        Value::Int(i) => i.to_string(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        other => panic!("unsupported test parameter {other:?}"),
    };
    let mut out = String::new();
    let mut next = 0;
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '?' => {
                out.push_str(&lit(&p[next]));
                next += 1;
            }
            '$' if chars.peek().is_some_and(char::is_ascii_digit) => {
                let mut n = String::new();
                while let Some(d) = chars.next_if(char::is_ascii_digit) {
                    n.push(d);
                }
                out.push_str(&lit(&p[n.parse::<usize>().unwrap() - 1]));
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Run every statement of a generated script.
async fn apply(c: &Conn, d: Dialect, script: &str) -> Result<(), String> {
    for st in tabula_sql::split(script, d) {
        query(c, &st.text).await?;
    }
    Ok(())
}

async fn apply_changes(c: &Conn, d: Dialect, changes: &[SchemaChange]) -> Result<(), String> {
    for ch in changes {
        match ch {
            SchemaChange::AddTable { ddl, .. } | SchemaChange::DropTable { ddl, .. } => {
                apply(c, d, ddl).await?
            }
            SchemaChange::AlterTable { statements, .. }
            | SchemaChange::Object { statements, .. } => {
                for s in statements {
                    apply(c, d, s).await?;
                }
            }
        }
    }
    Ok(())
}

async fn count(c: &Conn, table: &str) -> i64 {
    let r = query(c, &format!("SELECT COUNT(*) FROM {table}"))
        .await
        .unwrap();
    match &r[0][0] {
        Value::Int(i) => *i,
        Value::Decimal(s) | Value::Text(s) => s.parse().unwrap(),
        other => panic!("unexpected count {other:?}"),
    }
}

fn col(n: &str, t: &str, nullable: bool, d: Option<&str>, pk: bool, ai: bool) -> Column {
    Column {
        name: n.into(),
        type_name: t.into(),
        nullable,
        default: d.map(Into::into),
        primary_key: pk,
        auto_increment: ai,
        comment: None,
    }
}

fn parent() -> Table {
    Table {
        name: "tmit_par".into(),
        columns: vec![
            col("a", "integer", false, None, false, false),
            col("b", "integer", false, None, false, false),
        ],
        indexes: vec![],
        constraints: vec![Constraint {
            name: "tmit_par_pk".into(),
            kind: ConstraintKind::PrimaryKey {
                columns: vec!["a".into(), "b".into()],
            },
        }],
        comment: Some("parent's table".into()),
    }
}

fn child() -> Table {
    let mut email = col("email", "varchar(100)", true, None, false, false);
    email.comment = Some("contact \\ e-mail".into());
    Table {
        name: "tmit_ch".into(),
        columns: vec![
            col("id", "integer", false, None, true, true),
            col("pa", "integer", true, None, false, false),
            col("pb", "integer", true, None, false, false),
            col("qty", "integer", false, Some("0"), false, false),
            email,
        ],
        indexes: vec![Index {
            name: "tmit_ch_qty_idx".into(),
            columns: vec!["qty".into()],
            unique: false,
        }],
        constraints: vec![
            Constraint {
                name: "tmit_ch_uq".into(),
                kind: ConstraintKind::Unique {
                    columns: vec!["email".into()],
                },
            },
            Constraint {
                name: "tmit_ch_fk".into(),
                kind: ConstraintKind::ForeignKey {
                    columns: vec!["pa".into(), "pb".into()],
                    ref_schema: None,
                    ref_table: "tmit_par".into(),
                    ref_columns: vec!["a".into(), "b".into()],
                },
            },
            Constraint {
                name: "tmit_ch_ck".into(),
                kind: ConstraintKind::Check {
                    expression: "qty >= 0".into(),
                },
            },
        ],
        comment: None,
    }
}

/// The child table after a batch of changes of every supported kind.
fn child_v2() -> Table {
    let mut t = child();
    t.columns[3] = col("qty", "bigint", false, Some("1"), false, false);
    let mut email = col("email", "varchar(200)", false, Some("''"), false, false);
    email.comment = Some("changed".into());
    t.columns[4] = email;
    t.columns
        .push(col("note", "varchar(50)", false, None, false, false));
    t.indexes = vec![Index {
        name: "tmit_ch_pab_idx".into(),
        columns: vec!["pa".into(), "pb".into()],
        unique: false,
    }];
    t.constraints = vec![
        Constraint {
            name: "tmit_ch_uq2".into(),
            kind: ConstraintKind::Unique {
                columns: vec!["email".into(), "qty".into()],
            },
        },
        t.constraints[1].clone(),
        Constraint {
            name: "tmit_ch_ck2".into(),
            kind: ConstraintKind::Check {
                expression: "qty >= -1".into(),
            },
        },
    ];
    t.comment = Some("child".into());
    t
}

fn pk_table() -> Table {
    Table {
        name: "tmit_pk".into(),
        columns: vec![
            col("id", "integer", false, None, true, false),
            col("k", "integer", false, Some("0"), false, false),
        ],
        indexes: vec![],
        constraints: vec![],
        comment: None,
    }
}

fn pk_table_v2() -> Table {
    let mut t = pk_table();
    t.columns[0] = col("id", "integer", false, None, false, true);
    t.constraints.push(Constraint {
        name: "tmit_pk_pk2".into(),
        kind: ConstraintKind::PrimaryKey {
            columns: vec!["id".into(), "k".into()],
        },
    });
    t
}

fn cycle_tables() -> Vec<Table> {
    let t = |name: &str, other: &str| Table {
        name: name.into(),
        columns: vec![
            col("id", "integer", false, None, true, false),
            col("other_id", "integer", true, None, false, false),
        ],
        indexes: vec![],
        constraints: vec![Constraint {
            name: format!("{name}_fk"),
            kind: ConstraintKind::ForeignKey {
                columns: vec!["other_id".into()],
                ref_schema: None,
                ref_table: other.into(),
                ref_columns: vec!["id".into()],
            },
        }],
        comment: None,
    };
    vec![t("tmit_a", "tmit_b"), t("tmit_b", "tmit_a")]
}

fn objects(tables: Vec<Table>) -> SchemaObjects {
    SchemaObjects {
        tables,
        ..Default::default()
    }
}

const CLEANUP_TABLES: &[&str] = &[
    "tmit_ch",
    "tmit_par",
    "tmit_pk",
    "tmit_pk2",
    "tmit_dml",
    "tmit_empty",
];

async fn cleanup(c: &Conn, d: Dialect) {
    let _ = query(c, "DROP VIEW IF EXISTS tmit_mv").await;
    if d == Dialect::Postgres {
        let _ = query(c, "DROP MATERIALIZED VIEW IF EXISTS tmit_mv").await;
        let _ = query(c, "DROP TABLE IF EXISTS tmit_a, tmit_b CASCADE").await;
    } else if d == Dialect::MySql {
        let _ = query(c, "SET FOREIGN_KEY_CHECKS = 0").await;
        let _ = query(c, "DROP TABLE IF EXISTS tmit_a, tmit_b").await;
        let _ = query(c, "SET FOREIGN_KEY_CHECKS = 1").await;
    } else {
        let _ = query(c, "DROP TABLE IF EXISTS tmit_a").await;
        let _ = query(c, "DROP TABLE IF EXISTS tmit_b").await;
    }
    for t in CLEANUP_TABLES {
        let _ = query(c, &format!("DROP TABLE IF EXISTS {t}")).await;
        let _ = query(c, &format!("DROP TABLE IF EXISTS _tabula_new_{t}")).await;
    }
}

async fn scenario(c: &Conn, d: Dialect, schema: Option<&str>) -> Result<(), String> {
    // --- create in FK order (source lists the child first) ---------------------------------
    let src = objects(vec![child(), parent()]);
    let diff = compare_schemas(d, schema, &src, &objects(vec![]));
    apply_changes(c, d, &diff.changes).await?;

    // comments landed (with quote / backslash escaping intact)
    let comments = match d {
        Dialect::Postgres => Some(
            "SELECT obj_description('tmit_par'::regclass, 'pg_class'), \
             col_description('tmit_ch'::regclass, 5)",
        ),
        Dialect::MySql => Some(
            "SELECT (SELECT table_comment FROM information_schema.tables \
               WHERE table_schema = DATABASE() AND table_name = 'tmit_par'), \
             (SELECT column_comment FROM information_schema.columns \
               WHERE table_schema = DATABASE() AND table_name = 'tmit_ch' AND column_name = 'email')",
        ),
        _ => None,
    };
    if let Some(sql) = comments {
        let r = query(c, sql).await?;
        assert_eq!(
            r[0],
            vec![
                Value::Text("parent's table".into()),
                Value::Text("contact \\ e-mail".into())
            ]
        );
    }

    // auto-increment works without supplying `id`
    query(c, "INSERT INTO tmit_par (a, b) VALUES (1, 2)").await?;
    query(
        c,
        "INSERT INTO tmit_ch (pa, pb, qty, email) VALUES (1, 2, 5, 'x@y')",
    )
    .await?;
    query(
        c,
        "INSERT INTO tmit_ch (pa, pb, qty, email) VALUES (1, 2, 6, 'z@y')",
    )
    .await?;
    let ids = query(c, "SELECT id FROM tmit_ch ORDER BY id").await?;
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0][0], ids[1][0]);
    assert!(!ids[0][0].is_null());
    // composite FK is enforced (SQLite only when foreign_keys = ON, which we set)
    assert!(
        query(
            c,
            "INSERT INTO tmit_ch (pa, pb, qty, email) VALUES (9, 9, 1, 'q')"
        )
        .await
        .is_err(),
        "FK not enforced"
    );

    // --- alter a populated table ------------------------------------------------------------
    let stmts = diff_table(d, schema, &child(), &child_v2());
    for s in &stmts {
        apply(c, d, s).await?;
    }
    assert_eq!(count(c, "tmit_ch").await, 2);
    query(c, "SELECT note FROM tmit_ch").await?;
    if d == Dialect::Sqlite {
        let bad = query(c, "PRAGMA foreign_key_check").await?;
        assert!(bad.is_empty(), "{bad:?}");
    }
    // ...and back again (drops the added column, restores types / constraints).
    let stmts = diff_table(d, schema, &child_v2(), &child());
    for s in &stmts {
        apply(c, d, s).await?;
    }
    assert_eq!(count(c, "tmit_ch").await, 2);

    // --- primary key + auto-increment change, rename, and back -------------------------------
    apply(c, d, &generate_table_ddl(d, schema, &pk_table())).await?;
    query(c, "INSERT INTO tmit_pk (id, k) VALUES (100, 1)").await?;
    for s in diff_table(d, schema, &pk_table(), &pk_table_v2()) {
        apply(c, d, &s).await?;
    }
    if d != Dialect::Sqlite {
        // identity / AUTO_INCREMENT now active; (same id, different k) allowed by new PK
        query(c, "INSERT INTO tmit_pk (k) VALUES (2)").await?;
    }
    for s in diff_table(d, schema, &pk_table_v2(), &pk_table()) {
        apply(c, d, &s).await?;
    }
    let mut renamed = pk_table();
    renamed.name = "tmit_pk2".into();
    for s in diff_table(d, schema, &pk_table(), &renamed) {
        apply(c, d, &s).await?;
    }
    count(c, "tmit_pk2").await;
    apply(
        c,
        d,
        &tabula_meta::generate_drop_table_ddl(d, schema, "tmit_pk2"),
    )
    .await?;

    // --- DML templates with a PK defined as a table constraint ------------------------------
    let dml_t = Table {
        name: "tmit_dml".into(),
        columns: vec![
            col("id", "integer", false, None, false, false),
            col("v", "varchar(20)", true, None, false, false),
        ],
        indexes: vec![],
        constraints: vec![Constraint {
            name: "tmit_dml_pk".into(),
            kind: ConstraintKind::PrimaryKey {
                columns: vec!["id".into()],
            },
        }],
        comment: None,
    };
    apply(c, d, &generate_table_ddl(d, schema, &dml_t)).await?;
    let dml = generate_dml_templates(d, schema, &dml_t);
    let strip = |s: &str| s.trim_end_matches(';').to_string();
    query_params(
        c,
        &strip(&dml.insert),
        &[Value::Int(1), Value::Text("a".into())],
    )
    .await?;
    query_params(
        c,
        &strip(&dml.insert),
        &[Value::Int(2), Value::Text("b".into())],
    )
    .await?;
    query_params(
        c,
        &strip(&dml.update),
        &[Value::Text("z".into()), Value::Int(1)],
    )
    .await?;
    let v = query(c, "SELECT v FROM tmit_dml WHERE id = 2").await?;
    assert_eq!(
        v[0][0],
        Value::Text("b".into()),
        "update touched other rows"
    );
    query_params(c, &strip(&dml.delete), &[Value::Int(1)]).await?;
    assert_eq!(count(c, "tmit_dml").await, 1);
    apply(
        c,
        d,
        &tabula_meta::generate_drop_table_ddl(d, schema, "tmit_dml"),
    )
    .await?;

    // --- materialized view (plain view off PostgreSQL) --------------------------------------
    let mv = View {
        name: "tmit_mv".into(),
        materialized: true,
        definition: "SELECT 1 AS x".into(),
    };
    apply(c, d, &generate_view_ddl(d, schema, &mv)).await?;
    query(c, "SELECT x FROM tmit_mv").await?;
    if d == Dialect::Postgres {
        query(c, "DROP MATERIALIZED VIEW tmit_mv").await?;
    } else {
        query(c, "DROP VIEW tmit_mv").await?;
    }

    // --- zero-column table: valid on PostgreSQL, a comment elsewhere ------------------------
    let empty = Table {
        name: "tmit_empty".into(),
        columns: vec![],
        indexes: vec![],
        constraints: vec![],
        comment: None,
    };
    let ddl = generate_table_ddl(d, schema, &empty);
    if d == Dialect::Postgres {
        apply(c, d, &ddl).await?;
        query(c, "DROP TABLE tmit_empty").await?;
    } else {
        assert!(tabula_sql::split(&ddl, d).is_empty(), "{ddl}");
    }

    // --- FK cycle: create then drop ---------------------------------------------------------
    let diff = compare_schemas(d, schema, &objects(cycle_tables()), &objects(vec![]));
    apply_changes(c, d, &diff.changes).await?;
    let diff = compare_schemas(d, schema, &objects(vec![]), &objects(cycle_tables()));
    apply_changes(c, d, &diff.changes).await?;

    // --- drop parent + child in reverse dependency order ------------------------------------
    let diff = compare_schemas(
        d,
        schema,
        &objects(vec![]),
        &objects(vec![parent(), child()]),
    );
    apply_changes(c, d, &diff.changes).await?;
    Ok(())
}

async fn run(c: Conn, d: Dialect, schema: Option<&str>) {
    cleanup(&c, d).await;
    let res = scenario(&c, d, schema).await;
    cleanup(&c, d).await;
    if let Err(e) = res {
        panic!("{d:?} (schema {schema:?}): {e}");
    }
}

async fn sqlite(name: &str) -> (Conn, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "tabula-compare-it-{}-{name}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut cfg = ConnectionConfig::new(DriverKind::Sqlite);
    cfg.database = Some(path.to_string_lossy().into_owned());
    let c = tabula_drivers::connect(&cfg, None).await.unwrap();
    query(&c, "PRAGMA foreign_keys = ON").await.unwrap();
    (c, path)
}

#[tokio::test]
async fn sqlite_generated_ddl_applies() {
    for (name, schema) in [("main", Some("main")), ("none", None)] {
        let (c, path) = sqlite(name).await;
        run(c, Dialect::Sqlite, schema).await;
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn postgres_generated_ddl_applies() {
    let Ok(url) = std::env::var("TABULA_TEST_PG_URL") else {
        return;
    };
    let c = tabula_drivers::connect(&ConnectionConfig::from_url(&url).unwrap(), None)
        .await
        .unwrap();
    run(c, Dialect::Postgres, Some("public")).await;
}

#[tokio::test]
async fn mysql_generated_ddl_applies() {
    let Ok(url) = std::env::var("TABULA_TEST_MYSQL_URL") else {
        return;
    };
    let cfg = ConnectionConfig::from_url(&url).unwrap();
    let db = cfg.database.clone().expect("database in URL");
    let c = tabula_drivers::connect(&cfg, None).await.unwrap();
    run(c, Dialect::MySql, Some(&db)).await;
}
