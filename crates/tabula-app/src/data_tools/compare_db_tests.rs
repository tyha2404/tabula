//! Schema / data compare against real servers (S12 acceptance): run when
//! `TABULA_TEST_PG_URL` (and for the cross-server test
//! `TABULA_TEST_MYSQL_URL`) are set, see `scripts/test-db.sh`.
//! `TABULA_TEST_BIG_ROWS` sets the size of the large-table data compare
//! (default 20 000; the acceptance criterion uses 1 000 000).
//! All objects are named `s12b_*` and dropped at the end.

use std::sync::Arc;
use std::time::Instant;

use tabula_compare::{
    CompareProgress, DataDiff, DiffCounts, compare_schemas, compare_streams, ordered_select,
};
use tabula_core::{Connection, ConnectionConfig};
use tabula_meta::qual_name;
use tabula_sql::Dialect;

use super::logic::{diff_items, migration_script, sync_script};
use super::{query, run_script};

async fn connect(url: &str) -> Arc<dyn Connection> {
    let config = ConnectionConfig::from_url(url).unwrap();
    tabula_drivers::connect(&config, None).await.unwrap()
}

async fn exec(conn: &dyn Connection, sql: &str) {
    for stmt in tabula_sql::split(sql, Dialect::Postgres) {
        query(conn, &stmt.text)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", stmt.text));
    }
}

/// Objects present in both schemas.
fn base(s: &str) -> String {
    format!(
        r#"
CREATE SCHEMA {s};
CREATE TABLE {s}.customers (id int PRIMARY KEY, name text NOT NULL, email text);
CREATE TABLE {s}.orders (id serial PRIMARY KEY, customer_id int REFERENCES {s}.customers(id), total numeric(10,2), status text);
CREATE TABLE {s}.items (id int PRIMARY KEY, sku text);
CREATE TABLE {s}.legacy (id int PRIMARY KEY, code text);
CREATE VIEW {s}.v_items AS SELECT id, sku FROM {s}.items;
CREATE MATERIALIZED VIEW {s}.mv_stale AS SELECT count(*) AS n FROM {s}.orders;
CREATE SEQUENCE {s}.seq_common;
CREATE FUNCTION {s}.trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE FUNCTION {s}.f_total(x numeric) RETURNS numeric LANGUAGE sql AS 'SELECT x * 2';
CREATE FUNCTION {s}.f_ret(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1';
CREATE PROCEDURE {s}.p_changed() LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'v1'; END $$;
CREATE TRIGGER trg_orders BEFORE INSERT ON {s}.orders FOR EACH ROW EXECUTE FUNCTION {s}.trg_fn();
"#
    )
}

/// The source: what the target must become (~30 differences).
fn source_extra(s: &str) -> String {
    format!(
        r#"
CREATE TABLE {s}.categories (id int PRIMARY KEY, title text NOT NULL);
CREATE TABLE {s}.products (id int PRIMARY KEY, category_id int REFERENCES {s}.categories(id), price numeric(8,2) DEFAULT 0);
ALTER TABLE {s}.customers ADD COLUMN phone text;
DROP VIEW {s}.v_items;
ALTER TABLE {s}.items ALTER COLUMN sku TYPE varchar(40);
CREATE VIEW {s}.v_items AS SELECT id, sku FROM {s}.items;
ALTER TABLE {s}.orders ALTER COLUMN status SET DEFAULT 'new';
ALTER TABLE {s}.legacy ADD CONSTRAINT legacy_code_key UNIQUE (code);
CREATE INDEX idx_orders_customer ON {s}.orders (customer_id);
CREATE VIEW {s}.v_customer_orders AS SELECT c.name, o.total, o.status FROM {s}.customers c JOIN {s}.orders o ON o.customer_id = c.id;
CREATE VIEW {s}.v_on_v AS SELECT name FROM {s}.v_customer_orders;
CREATE VIEW {s}.v_new AS SELECT id FROM {s}.products;
CREATE VIEW {s}.v_cat AS SELECT p.id, c.title FROM {s}.products p JOIN {s}.categories c ON c.id = p.category_id;
CREATE MATERIALIZED VIEW {s}.mv_totals AS SELECT sum(total) AS total FROM {s}.orders;
DROP MATERIALIZED VIEW {s}.mv_stale;
CREATE MATERIALIZED VIEW {s}.mv_stale AS SELECT count(*) AS n, max(total) AS top FROM {s}.orders;
CREATE SEQUENCE {s}.seq_new;
CREATE SEQUENCE {s}.seq_type AS integer;
CREATE OR REPLACE FUNCTION {s}.f_total(x numeric) RETURNS numeric LANGUAGE sql AS 'SELECT x * 3';
CREATE FUNCTION {s}.f_new(a text) RETURNS text LANGUAGE sql AS 'SELECT upper(a)';
DROP FUNCTION {s}.f_ret(int);
CREATE FUNCTION {s}.f_ret(x int) RETURNS bigint LANGUAGE sql AS 'SELECT (x + 1)::bigint';
CREATE PROCEDURE {s}.p_new(n int) LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '%', n; END $$;
CREATE OR REPLACE PROCEDURE {s}.p_changed() LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'v2'; END $$;
CREATE OR REPLACE FUNCTION {s}.trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.status := coalesce(NEW.status, 'new'); RETURN NEW; END $$;
CREATE FUNCTION {s}.trg_fn2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
DROP TRIGGER trg_orders ON {s}.orders;
CREATE TRIGGER trg_orders BEFORE INSERT OR UPDATE ON {s}.orders FOR EACH ROW EXECUTE FUNCTION {s}.trg_fn();
CREATE TRIGGER trg_new BEFORE UPDATE ON {s}.customers FOR EACH ROW EXECUTE FUNCTION {s}.trg_fn2();
CREATE TRIGGER trg_products AFTER INSERT ON {s}.products FOR EACH ROW EXECUTE FUNCTION {s}.trg_fn2();
"#
    )
}

/// What only the target has (removed by the migration).
fn target_extra(s: &str) -> String {
    format!(
        r#"
CREATE TABLE {s}.obsolete (id int PRIMARY KEY);
CREATE TABLE {s}.tmp_import (line int, raw text);
CREATE VIEW {s}.v_customer_orders AS SELECT c.name, o.total FROM {s}.customers c JOIN {s}.orders o ON o.customer_id = c.id;
CREATE VIEW {s}.v_on_v AS SELECT name FROM {s}.v_customer_orders;
CREATE VIEW {s}.v_old AS SELECT id FROM {s}.obsolete;
CREATE MATERIALIZED VIEW {s}.mv_gone AS SELECT 1 AS one;
CREATE SEQUENCE {s}.seq_old;
CREATE SEQUENCE {s}.seq_type AS bigint;
CREATE FUNCTION {s}.f_old() RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE PROCEDURE {s}.p_old() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$;
CREATE TRIGGER trg_old BEFORE INSERT ON {s}.items FOR EACH ROW EXECUTE FUNCTION {s}.trg_fn();
"#
    )
}

#[tokio::test]
async fn postgres_schema_compare_roundtrip() {
    let Ok(url) = std::env::var("TABULA_TEST_PG_URL") else {
        return;
    };
    let conn = connect(&url).await;
    let (src, tgt) = ("s12b_src", "s12b_tgt");
    exec(
        &*conn,
        &format!("DROP SCHEMA IF EXISTS {src} CASCADE; DROP SCHEMA IF EXISTS {tgt} CASCADE;"),
    )
    .await;
    exec(&*conn, &base(src)).await;
    exec(&*conn, &source_extra(src)).await;
    exec(&*conn, &base(tgt)).await;
    exec(&*conn, &target_extra(tgt)).await;

    let started = Instant::now();
    let s_obj = tabula_introspect::introspect_schema(&*conn, src)
        .await
        .unwrap();
    let t_obj = tabula_introspect::introspect_schema(&*conn, tgt)
        .await
        .unwrap();
    let diff = compare_schemas(Dialect::Postgres, Some(tgt), &s_obj, &t_obj);
    let items = diff_items(&diff);
    let real: Vec<String> = items
        .iter()
        .filter(|i| i.note.is_none())
        .map(|i| format!("{:?} {} {}", i.kind, i.object.label(), i.name))
        .collect();
    eprintln!(
        "schema compare: {} differing objects (+{} re-created) in {:?}:\n  {}",
        real.len(),
        items.len() - real.len(),
        started.elapsed(),
        real.join("\n  ")
    );
    assert!(
        real.len() >= 30,
        "expected ~31 differences, got {}",
        real.len()
    );
    for expected in [
        "Added table products",
        "Removed table obsolete",
        "Changed table items",
        "Changed view v_customer_orders",
        "Added materialized view mv_totals",
        "Changed materialized view mv_stale",
        "Removed materialized view mv_gone",
        "Added sequence seq_new",
        "Changed sequence seq_type",
        "Removed sequence seq_old",
        "Changed function f_total(x numeric)",
        "Changed function f_ret(x integer)",
        "Added procedure p_new(IN n integer)",
        "Changed procedure p_changed()",
        "Removed function f_old()",
        "Changed trigger orders.trg_orders",
        "Added trigger products.trg_products",
        "Removed trigger items.trg_old",
    ] {
        assert!(
            real.iter().any(|r| r == expected),
            "missing `{expected}` in {real:#?}"
        );
    }
    assert!(
        items
            .iter()
            .any(|i| i.note.is_some() && i.name == "v_items"),
        "v_items depends on the altered items table"
    );

    let script = migration_script(&diff, &items, &vec![true; items.len()], "test");
    let statements: Vec<String> = tabula_sql::split(&script, Dialect::Postgres)
        .into_iter()
        .map(|s| s.text)
        .collect();
    run_script(conn.clone(), statements)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{script}"));

    let t_obj = tabula_introspect::introspect_schema(&*conn, tgt)
        .await
        .unwrap();
    let again = compare_schemas(Dialect::Postgres, Some(tgt), &s_obj, &t_obj);
    assert!(
        again.changes.is_empty(),
        "re-compare after applying:\n{:#?}\nscript:\n{script}",
        again.changes
    );

    exec(
        &*conn,
        &format!("DROP SCHEMA {src} CASCADE; DROP SCHEMA {tgt} CASCADE;"),
    )
    .await;
}

/// Compare `table` of two connections of the same dialect and schema.
async fn data_compare(
    s_conn: &Arc<dyn Connection>,
    t_conn: &Arc<dyn Connection>,
    dialect: Dialect,
    schema: &str,
    table: &str,
    columns: &[String],
    keys: &[(String, String)],
) -> (DataDiff, DiffCounts, String) {
    let key_idx: Vec<usize> = keys
        .iter()
        .map(|(k, _)| columns.iter().position(|c| c == k).unwrap())
        .collect();
    let s_sql = ordered_select(dialect, Some(schema), table, columns, keys);
    let t_sql = ordered_select(dialect, Some(schema), table, columns, keys);
    let progress = CompareProgress::default();
    let (diff, counts, truncated) = compare_streams(
        s_conn.clone(),
        &s_sql,
        t_conn.clone(),
        &t_sql,
        key_idx.clone(),
        100_000,
        &progress,
    )
    .await
    .unwrap();
    assert!(!truncated);
    let target = qual_name(dialect, Some(schema), table);
    let script = sync_script(dialect, &target, columns, &key_idx, &diff);
    (diff, counts, script)
}

#[tokio::test]
async fn postgres_large_table_data_compare() {
    let Ok(url) = std::env::var("TABULA_TEST_PG_URL") else {
        return;
    };
    let rows: i64 = std::env::var("TABULA_TEST_BIG_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let conn = connect(&url).await;
    let t_conn = connect(&url).await;
    // Steps (multiples of 10) spreading the deleted / updated ids over the
    // table; deleted ids end in 0, updated ids in 5.
    let del_step = (rows / 31 / 10 * 10).max(10);
    let upd_step = (rows / 41 / 10 * 10).max(10);
    exec(
        &*conn,
        &format!(
            "DROP TABLE IF EXISTS public.s12b_big_src; DROP TABLE IF EXISTS public.s12b_big_tgt;
             CREATE TABLE public.s12b_big_src (id int PRIMARY KEY, code text NOT NULL, qty int, price numeric(10,2), note text);
             INSERT INTO public.s12b_big_src SELECT i, 'c' || i, i % 100, (i % 1000) / 4.0, CASE WHEN i % 3 = 0 THEN NULL ELSE 'n' || i END FROM generate_series(1, {rows}) i;
             CREATE TABLE public.s12b_big_tgt (LIKE public.s12b_big_src INCLUDING ALL);
             INSERT INTO public.s12b_big_tgt SELECT * FROM public.s12b_big_src;
             DELETE FROM public.s12b_big_tgt WHERE id % {del_step} = 0 AND id <= 30 * {del_step};
             INSERT INTO public.s12b_big_tgt SELECT {rows} + i, 'x' || i, 1, 1.5, 'extra' FROM generate_series(1, 30) i;
             UPDATE public.s12b_big_tgt SET qty = -1, note = 'changed' WHERE id % {upd_step} = 5 AND id <= 40 * {upd_step};
             ANALYZE public.s12b_big_src; ANALYZE public.s12b_big_tgt;"
        ),
    )
    .await;
    // 30 rows only in the source, 30 only in the target, 40 changed.
    let columns: Vec<String> = ["id", "code", "qty", "price", "note"]
        .map(String::from)
        .into();
    let keys = vec![("id".to_string(), "integer".to_string())];
    let run = |conn: Arc<dyn Connection>, t_conn: Arc<dyn Connection>| {
        let columns = columns.clone();
        let keys = keys.clone();
        async move {
            let s_sql = ordered_select(
                Dialect::Postgres,
                Some("public"),
                "s12b_big_src",
                &columns,
                &keys,
            );
            let t_sql = ordered_select(
                Dialect::Postgres,
                Some("public"),
                "s12b_big_tgt",
                &columns,
                &keys,
            );
            let progress = CompareProgress::default();
            let started = Instant::now();
            let (diff, counts, truncated) =
                compare_streams(conn, &s_sql, t_conn, &t_sql, vec![0], 100_000, &progress)
                    .await
                    .unwrap();
            (diff, counts, truncated, started.elapsed())
        }
    };
    let (diff, counts, truncated, elapsed) = run(conn.clone(), t_conn.clone()).await;
    eprintln!("data compare of 2 x {rows} rows: {counts:?} in {elapsed:?}");
    assert!(!truncated);
    assert_eq!(counts.only_in_source, 30, "{counts:?}");
    assert_eq!(counts.only_in_target, 30, "{counts:?}");
    assert_eq!(counts.different, 40, "{counts:?}");
    assert_eq!(counts.differences(), 100);
    assert_eq!(counts.equal, rows as u64 - 70);

    let script = sync_script(
        Dialect::Postgres,
        "\"public\".\"s12b_big_tgt\"",
        &columns,
        &[0],
        &diff,
    );
    let statements: Vec<String> = tabula_sql::split(&script, Dialect::Postgres)
        .into_iter()
        .map(|s| s.text)
        .collect();
    assert_eq!(statements.len(), 100);
    run_script(t_conn.clone(), statements).await.unwrap();
    let (_, counts, _, elapsed) = run(conn.clone(), t_conn.clone()).await;
    eprintln!("re-compare after sync: {counts:?} in {elapsed:?}");
    assert_eq!(counts.differences(), 0);
    assert_eq!(counts.equal, rows as u64);

    exec(
        &*conn,
        "DROP TABLE public.s12b_big_src; DROP TABLE public.s12b_big_tgt;",
    )
    .await;
}

#[tokio::test]
async fn postgres_to_mysql_text_key_data_compare() {
    let (Ok(pg_url), Ok(my_url)) = (
        std::env::var("TABULA_TEST_PG_URL"),
        std::env::var("TABULA_TEST_MYSQL_URL"),
    ) else {
        return;
    };
    let pg = connect(&pg_url).await;
    let my = connect(&my_url).await;
    let my_db = ConnectionConfig::from_url(&my_url)
        .unwrap()
        .database
        .unwrap_or_else(|| "tabula".into());
    // Keys whose order differs between linguistic collations and byte order.
    exec(
        &*pg,
        "DROP TABLE IF EXISTS public.s12b_mix;
         CREATE TABLE public.s12b_mix (code varchar(40) PRIMARY KEY, qty int, note text);
         INSERT INTO public.s12b_mix SELECT 'k' || i, i, 'n' || i FROM generate_series(1, 3000) i;
         INSERT INTO public.s12b_mix VALUES ('Banana', 1, 'b'), ('apple', 2, 'a'), ('Éclair', 3, 'e'),
             ('Zulu', 4, 'z'), ('cherry', 5, 'c'), ('_under', 6, 'u'), ('Ärger', 7, 'ä');",
    )
    .await;
    for stmt in [
        "DROP TABLE IF EXISTS s12b_mix".to_string(),
        "CREATE TABLE s12b_mix (code varchar(40) PRIMARY KEY, qty int, note text) \
         DEFAULT CHARSET utf8mb4"
            .to_string(),
    ] {
        query(&*my, &stmt).await.unwrap();
    }
    // Copy through the sync script itself (everything is "only in source").
    let columns: Vec<String> = ["code", "qty", "note"].map(String::from).into();
    let pg_keys = vec![("code".to_string(), "character varying(40)".to_string())];
    let my_keys = vec![("code".to_string(), "varchar(40)".to_string())];
    let compare = || async {
        let s_sql = ordered_select(
            Dialect::Postgres,
            Some("public"),
            "s12b_mix",
            &columns,
            &pg_keys,
        );
        let t_sql = ordered_select(Dialect::MySql, Some(&my_db), "s12b_mix", &columns, &my_keys);
        let progress = CompareProgress::default();
        compare_streams(
            pg.clone(),
            &s_sql,
            my.clone(),
            &t_sql,
            vec![0],
            100_000,
            &progress,
        )
        .await
        .unwrap()
    };
    let target = qual_name(Dialect::MySql, Some(&my_db), "s12b_mix");
    let (diff, counts, _) = compare().await;
    assert_eq!(counts.only_in_source, 3007);
    let script = sync_script(Dialect::MySql, &target, &columns, &[0], &diff);
    let statements: Vec<String> = tabula_sql::split(&script, Dialect::MySql)
        .into_iter()
        .map(|s| s.text)
        .collect();
    run_script(my.clone(), statements).await.unwrap();
    // Now make 10 differences on the MySQL side.
    for stmt in [
        "DELETE FROM s12b_mix WHERE code IN ('apple', 'k10', 'k20')",
        "UPDATE s12b_mix SET qty = -1 WHERE code IN ('Éclair', 'Zulu', 'k100', 'k2000')",
        "INSERT INTO s12b_mix VALUES ('ýes', 1, 'x'), ('Mango', 2, 'm'), ('k9999', 3, 'k')",
    ] {
        query(&*my, stmt).await.unwrap();
    }
    let (diff, counts, _) = compare().await;
    eprintln!("PG -> MySQL text-key compare: {counts:?}");
    assert_eq!(counts.only_in_source, 3, "{counts:?}");
    assert_eq!(counts.different, 4, "{counts:?}");
    assert_eq!(counts.only_in_target, 3, "{counts:?}");
    assert_eq!(counts.duplicates, 0);
    let script = sync_script(Dialect::MySql, &target, &columns, &[0], &diff);
    let statements: Vec<String> = tabula_sql::split(&script, Dialect::MySql)
        .into_iter()
        .map(|s| s.text)
        .collect();
    run_script(my.clone(), statements).await.unwrap();
    let (_, counts, _) = compare().await;
    assert_eq!(counts.differences(), 0, "{counts:?}");
    assert_eq!(counts.equal, 3007);

    exec(&*pg, "DROP TABLE public.s12b_mix;").await;
    query(&*my, "DROP TABLE s12b_mix").await.unwrap();
}

/// Text keys on SQLite, two database files.
#[tokio::test]
async fn sqlite_data_compare_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("s12b.db").display());
    let a = connect(&url).await;
    let other = format!("sqlite://{}", dir.path().join("s12b_t.db").display());
    let b = connect(&other).await;
    for (conn, extra) in [(&a, "('d', 4)"), (&b, "('e', 5)")] {
        query(&**conn, "CREATE TABLE s12b_t (k TEXT PRIMARY KEY, v INT)")
            .await
            .unwrap();
        query(
            &**conn,
            &format!("INSERT INTO s12b_t VALUES ('B', 1), ('a', 2), ('c', 3), {extra}"),
        )
        .await
        .unwrap();
    }
    query(&*b, "UPDATE s12b_t SET v = 9 WHERE k = 'a'")
        .await
        .unwrap();
    let columns: Vec<String> = ["k", "v"].map(String::from).into();
    let keys = vec![("k".to_string(), "TEXT".to_string())];
    let (diff, counts, script) =
        data_compare(&a, &b, Dialect::Sqlite, "main", "s12b_t", &columns, &keys).await;
    assert_eq!(
        (
            counts.only_in_source,
            counts.only_in_target,
            counts.different,
            counts.equal
        ),
        (1, 1, 1, 2)
    );
    assert_eq!(diff.different.len(), 1);
    let statements: Vec<String> = tabula_sql::split(&script, Dialect::Sqlite)
        .into_iter()
        .map(|s| s.text)
        .collect();
    run_script(b.clone(), statements).await.unwrap();
    let (_, counts, _) =
        data_compare(&a, &b, Dialect::Sqlite, "main", "s12b_t", &columns, &keys).await;
    assert_eq!(counts.differences(), 0);
}
