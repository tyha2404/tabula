//! Introspection of a SQLite database (always runs, on temporary files).

mod common;

use common::*;
use tabula_core::Connection;
use tabula_introspect::{introspect_schema, introspect_table};
use tabula_meta::{Column, Constraint, ConstraintKind, Index, View};
use tabula_sql::Dialect;

const FIXTURE: &str = r#"
CREATE TABLE customers ( -- People who buy
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    email VARCHAR(200) NOT NULL, -- Login e-mail
    name TEXT NOT NULL DEFAULT 'anon',
    note TEXT DEFAULT 'it''s',
    credit NUMERIC(10,2) NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    referrer_id INTEGER,
    CONSTRAINT customers_email_key UNIQUE (email),
    CONSTRAINT customers_referrer_fk FOREIGN KEY (referrer_id) REFERENCES customers (id),
    CONSTRAINT customers_credit_check CHECK (credit >= 0)
);
CREATE TABLE orders (
    region CHAR(2) NOT NULL,
    order_no INTEGER NOT NULL,
    customer_id INTEGER NOT NULL REFERENCES customers,
    status TEXT NOT NULL DEFAULT 'new',
    total NUMERIC(12,2),
    CONSTRAINT orders_pkey PRIMARY KEY (region, order_no)
);
CREATE INDEX orders_status_total_idx ON orders (status, total);
CREATE UNIQUE INDEX orders_customer_region_uidx ON orders (customer_id, region);
CREATE INDEX orders_lower_status_idx ON orders (lower(status));
CREATE INDEX orders_open_idx ON orders (status) WHERE status <> 'done';
CREATE TABLE order_lines (
    region CHAR(2) NOT NULL,
    order_no INTEGER NOT NULL,
    line_no INTEGER NOT NULL,
    qty INTEGER NOT NULL DEFAULT 1 CHECK (qty > 0),
    PRIMARY KEY (order_no, region, line_no),
    CONSTRAINT order_lines_order_fk FOREIGN KEY (region, order_no)
        REFERENCES orders (region, order_no)
);
CREATE TABLE plain_rowid (
    id INTEGER PRIMARY KEY,
    v TEXT
);
CREATE VIEW big_orders AS SELECT region, order_no, total FROM orders WHERE total > 100;
CREATE TRIGGER orders_status_trg AFTER INSERT ON orders
BEGIN
    UPDATE orders SET status = lower(NEW.status)
    WHERE region = NEW.region AND order_no = NEW.order_no;
END;
INSERT INTO customers (email) VALUES ('a@example.com');
"#;

fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>) -> Column {
    Column {
        name: name.into(),
        type_name: ty.into(),
        nullable,
        default: default.map(Into::into),
        primary_key: false,
        auto_increment: false,
        comment: None,
    }
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn introspects_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let main_path = dir.path().join("src.db");
    let rt_path = dir.path().join("rt.db");
    let conn = connect_url(&format!("sqlite://{}", main_path.display())).await;
    let conn: &dyn Connection = &*conn;
    exec_script(conn, Dialect::Sqlite, FIXTURE).await;

    let model = introspect_schema(conn, "main").await.unwrap();
    assert_eq!(model.schema, "main");
    check_model(&model);

    let one = introspect_table(conn, "main", "orders").await.unwrap();
    assert_eq!(one.as_ref(), Some(table(&model, "orders")));
    assert_eq!(introspect_table(conn, "main", "nope").await.unwrap(), None);
    assert_eq!(
        introspect_table(conn, "main", "big_orders").await.unwrap(),
        None
    );

    // Round trip into an attached database (exercises the schema argument).
    let attach = format!(
        "ATTACH DATABASE {} AS rt",
        tabula_introspect::quote_literal(
            tabula_core::DriverKind::Sqlite,
            &rt_path.display().to_string()
        )
    );
    exec(conn, &attach).await;
    recreate(conn, Dialect::Sqlite, &model, "rt").await;
    let again = introspect_schema(conn, "rt").await.unwrap();
    assert_eq!(round_trip_part(&again), round_trip_part(&model));

    // Names that need escaping as string literals.
    exec(
        conn,
        "CREATE TABLE rt.\"we'ird\\name\" (id INTEGER PRIMARY KEY, p INTEGER REFERENCES \"we'ird\\name\")",
    )
    .await;
    let t = introspect_table(conn, "rt", "we'ird\\name")
        .await
        .unwrap()
        .expect("odd table");
    assert!(t.columns[0].primary_key);
    assert!(matches!(
        &t.constraints[1].kind,
        ConstraintKind::ForeignKey { ref_columns, .. } if ref_columns == &names(&["id"])
    ));
    // The temp dir is removed when `dir` drops.
}

fn check_model(model: &tabula_meta::SchemaObjects) {
    let table_names: Vec<&str> = model.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        table_names,
        ["customers", "order_lines", "orders", "plain_rowid"]
    );

    let customers = table(model, "customers");
    assert_eq!(customers.comment.as_deref(), Some("People who buy"));
    let mut id = col("id", "INTEGER", false, None);
    id.primary_key = true;
    id.auto_increment = true;
    let mut email = col("email", "VARCHAR(200)", false, None);
    email.comment = Some("Login e-mail".into());
    assert_eq!(
        customers.columns,
        vec![
            id,
            email,
            col("name", "TEXT", false, Some("'anon'")),
            col("note", "TEXT", true, Some("'it''s'")),
            col("credit", "NUMERIC(10,2)", false, Some("0")),
            col("created_at", "TEXT", false, Some("(datetime('now'))")),
            col("referrer_id", "INTEGER", true, None),
        ]
    );
    assert_eq!(
        customers.constraints,
        vec![
            Constraint {
                name: String::new(),
                kind: ConstraintKind::PrimaryKey {
                    columns: names(&["id"])
                },
            },
            Constraint {
                name: "customers_email_key".into(),
                kind: ConstraintKind::Unique {
                    columns: names(&["email"])
                },
            },
            Constraint {
                name: "customers_referrer_fk".into(),
                kind: ConstraintKind::ForeignKey {
                    columns: names(&["referrer_id"]),
                    ref_schema: None,
                    ref_table: "customers".into(),
                    ref_columns: names(&["id"]),
                },
            },
            Constraint {
                name: "customers_credit_check".into(),
                kind: ConstraintKind::Check {
                    expression: "credit >= 0".into(),
                },
            },
        ]
    );
    assert!(customers.indexes.is_empty(), "{:?}", customers.indexes);

    let orders = table(model, "orders");
    assert_eq!(
        orders.constraints,
        vec![
            Constraint {
                name: "orders_pkey".into(),
                kind: ConstraintKind::PrimaryKey {
                    columns: names(&["region", "order_no"])
                },
            },
            // `REFERENCES customers` without columns -> the parent's key.
            Constraint {
                name: String::new(),
                kind: ConstraintKind::ForeignKey {
                    columns: names(&["customer_id"]),
                    ref_schema: None,
                    ref_table: "customers".into(),
                    ref_columns: names(&["id"]),
                },
            },
        ]
    );
    // Expression and partial indexes are skipped.
    assert_eq!(
        orders.indexes,
        vec![
            Index {
                name: "orders_customer_region_uidx".into(),
                columns: names(&["customer_id", "region"]),
                unique: true,
            },
            Index {
                name: "orders_status_total_idx".into(),
                columns: names(&["status", "total"]),
                unique: false,
            },
        ]
    );
    // Part of a composite key: not a rowid alias, not auto-increment.
    assert!(!orders.columns[1].auto_increment && orders.columns[1].primary_key);

    let lines = table(model, "order_lines");
    assert_eq!(
        lines.constraints,
        vec![
            Constraint {
                name: String::new(),
                kind: ConstraintKind::PrimaryKey {
                    columns: names(&["order_no", "region", "line_no"])
                },
            },
            Constraint {
                name: "order_lines_order_fk".into(),
                kind: ConstraintKind::ForeignKey {
                    columns: names(&["region", "order_no"]),
                    ref_schema: None,
                    ref_table: "orders".into(),
                    ref_columns: names(&["region", "order_no"]),
                },
            },
            Constraint {
                name: String::new(),
                kind: ConstraintKind::Check {
                    expression: "qty > 0".into(),
                },
            },
        ]
    );

    // A rowid alias without AUTOINCREMENT is NOT NULL but not auto_increment.
    let plain = table(model, "plain_rowid");
    assert!(!plain.columns[0].nullable && !plain.columns[0].auto_increment);

    assert_eq!(
        model.views,
        vec![View {
            name: "big_orders".into(),
            materialized: false,
            definition: "SELECT region, order_no, total FROM orders WHERE total > 100".into(),
        }]
    );
    assert!(model.sequences.is_empty() && model.routines.is_empty());
    assert_eq!(model.triggers.len(), 1);
    assert_eq!(model.triggers[0].name, "orders_status_trg");
    assert_eq!(model.triggers[0].table, "orders");
    assert!(
        model.triggers[0]
            .definition
            .starts_with("CREATE TRIGGER orders_status_trg AFTER INSERT ON orders")
            && model.triggers[0].definition.ends_with("END"),
        "{}",
        model.triggers[0].definition
    );
}
