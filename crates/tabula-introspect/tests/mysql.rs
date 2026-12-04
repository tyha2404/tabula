//! Introspection against a real MySQL server (`TABULA_TEST_MYSQL_URL`;
//! skipped when unset).
//!
//! The fixture lives in scratch databases. When the test user may not create
//! databases, the test connects as an administrator instead: the URL in
//! `TABULA_TEST_MYSQL_ADMIN_URL`, else the test URL with `root` / `root`
//! credentials (the docker setup of `scripts/test-db.sh`). Everything then
//! runs as that user, so routine bodies stay visible to the introspection.

mod common;

use std::sync::Arc;

use common::*;
use tabula_core::{Connection, ConnectionConfig};
use tabula_introspect::{introspect_schema, introspect_table};
use tabula_meta::{Column, Constraint, ConstraintKind, Index, RoutineKind};
use tabula_sql::Dialect;

const URL_VAR: &str = "TABULA_TEST_MYSQL_URL";

const FIXTURE: &str = r#"
CREATE TABLE customers (
    id INT NOT NULL AUTO_INCREMENT,
    email VARCHAR(200) NOT NULL COMMENT 'Login e-mail',
    name VARCHAR(100) NOT NULL DEFAULT 'anon',
    note VARCHAR(100) DEFAULT 'it''s a \\ test',
    label VARCHAR(20) DEFAULT ('x'),
    credit DECIMAL(10,2) NOT NULL DEFAULT 0,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    token CHAR(36) NOT NULL DEFAULT (uuid()),
    referrer_id INT NULL,
    PRIMARY KEY (id),
    CONSTRAINT customers_email_key UNIQUE (email),
    CONSTRAINT customers_referrer_fk FOREIGN KEY (referrer_id) REFERENCES customers (id),
    CONSTRAINT customers_credit_check CHECK (credit >= 0)
) COMMENT = 'People who buy';
CREATE TABLE orders (
    region CHAR(2) NOT NULL,
    order_no BIGINT NOT NULL,
    customer_id INT NOT NULL,
    status VARCHAR(20) NOT NULL DEFAULT 'new',
    total DECIMAL(12,2),
    PRIMARY KEY (region, order_no),
    CONSTRAINT orders_customer_fk FOREIGN KEY (customer_id) REFERENCES customers (id)
);
CREATE INDEX orders_status_total_idx ON orders (status, total);
CREATE UNIQUE INDEX orders_customer_region_uidx ON orders (customer_id, region);
CREATE INDEX orders_lower_status_idx ON orders ((lower(status)));
CREATE TABLE order_lines (
    region CHAR(2) NOT NULL,
    order_no BIGINT NOT NULL,
    line_no INT NOT NULL,
    qty INT NOT NULL DEFAULT 1,
    PRIMARY KEY (order_no, region, line_no),
    CONSTRAINT order_lines_order_fk FOREIGN KEY (region, order_no) REFERENCES orders (region, order_no),
    CONSTRAINT order_lines_qty_check CHECK (qty > 0)
);
CREATE VIEW big_orders AS SELECT region, order_no, total FROM orders WHERE total > 100;
CREATE FUNCTION add_tax(amount DECIMAL(12,2), rate DECIMAL(4,2)) RETURNS DECIMAL(12,2)
    DETERMINISTIC
    RETURN amount * (1 + rate);
CREATE PROCEDURE touch_customer(IN cid INT, OUT n INT)
BEGIN
    UPDATE customers SET name = name WHERE id = cid;
    SELECT ROW_COUNT() INTO n;
END;
CREATE TRIGGER orders_status_trg BEFORE INSERT ON orders
    FOR EACH ROW SET NEW.status = LOWER(NEW.status);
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

/// A connection allowed to create `db`, with `db` created.
async fn scratch_connection(url: &str, db: &str) -> Arc<dyn Connection> {
    let conn = connect_url(url).await;
    let create = format!("CREATE DATABASE `{db}`");
    if try_exec(&*conn, &create).await.is_ok() {
        return conn;
    }
    let admin = match std::env::var("TABULA_TEST_MYSQL_ADMIN_URL") {
        Ok(admin_url) => connect_url(&admin_url).await,
        Err(_) => {
            let mut config = ConnectionConfig::from_url(url).expect("valid URL");
            config.user = Some("root".into());
            config.password = Some("root".into());
            tabula_drivers::connect(&config, None)
                .await
                .expect("connect as root")
        }
    };
    exec(&*admin, &create).await;
    admin
}

#[tokio::test]
async fn introspects_and_round_trips() {
    let Ok(url) = std::env::var(URL_VAR) else {
        eprintln!("{URL_VAR} not set; skipping integration test");
        return;
    };
    let src = format!("tmit_{}", unique_suffix());
    let dst = format!("{src}_rt");
    let conn = scratch_connection(&url, &src).await;
    let conn = &*conn;
    with_cleanup(run(conn, &src, &dst), async {
        for s in [&src, &dst] {
            let _ = try_exec(conn, &format!("DROP DATABASE IF EXISTS `{s}`")).await;
        }
    })
    .await;
}

async fn run(conn: &dyn Connection, src: &str, dst: &str) {
    exec(conn, &format!("CREATE DATABASE `{dst}`")).await;
    exec(conn, &format!("USE `{src}`")).await;
    exec_script(conn, Dialect::MySql, FIXTURE).await;

    let model = introspect_schema(conn, src).await.unwrap();
    assert_eq!(model.schema, src);
    check_model(&model);

    let one = introspect_table(conn, src, "orders").await.unwrap();
    assert_eq!(one.as_ref(), Some(table(&model, "orders")));
    assert_eq!(introspect_table(conn, src, "nope").await.unwrap(), None);
    assert_eq!(
        introspect_table(conn, src, "big_orders").await.unwrap(),
        None
    );

    // Round trip. Views reference unqualified tables, so the target database
    // must be the current one when they are created.
    exec(conn, &format!("USE `{dst}`")).await;
    recreate(conn, Dialect::MySql, &model, dst).await;
    let again = introspect_schema(conn, dst).await.unwrap();
    assert_eq!(round_trip_part(&again), round_trip_part(&model));

    // A table name that needs quote and backslash escaping in literals.
    let odd = "we'ird\\name";
    exec(
        conn,
        &format!(
            "CREATE TABLE {}.{} (id INT PRIMARY KEY, v VARCHAR(10) DEFAULT 'a\\\\b')",
            tabula_meta::quote_ident(Dialect::MySql, dst),
            tabula_meta::quote_ident(Dialect::MySql, odd)
        ),
    )
    .await;
    let t = introspect_table(conn, dst, odd)
        .await
        .unwrap()
        .expect("odd table");
    assert_eq!(t.name, odd);
    assert!(t.columns[0].primary_key);
    assert_eq!(t.columns[1].default.as_deref(), Some(r"'a\\b'"));
}

fn check_model(model: &tabula_meta::SchemaObjects) {
    let table_names: Vec<&str> = model.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(table_names, ["customers", "order_lines", "orders"]);

    let customers = table(model, "customers");
    assert_eq!(customers.comment.as_deref(), Some("People who buy"));
    let mut id = col("id", "int", false, None);
    id.primary_key = true;
    id.auto_increment = true;
    let mut email = col("email", "varchar(200)", false, None);
    email.comment = Some("Login e-mail".into());
    assert_eq!(
        customers.columns,
        vec![
            id,
            email,
            col("name", "varchar(100)", false, Some("'anon'")),
            col("note", "varchar(100)", true, Some(r"'it''s a \\ test'")),
            col("label", "varchar(20)", true, Some("(_utf8mb4'x')")),
            col("credit", "decimal(10,2)", false, Some("0.00")),
            col("created_at", "timestamp", false, Some("CURRENT_TIMESTAMP")),
            col("token", "char(36)", false, Some("(uuid())")),
            col("referrer_id", "int", true, None),
        ]
    );
    assert_eq!(
        customers.constraints,
        vec![
            Constraint {
                name: "PRIMARY".into(),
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
                    expression: "(`credit` >= 0)".into(),
                },
            },
        ]
    );
    // The index MySQL created for customers_referrer_fk is not reported.
    assert!(customers.indexes.is_empty(), "{:?}", customers.indexes);

    let orders = table(model, "orders");
    let pk: Vec<&str> = orders
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(pk, ["region", "order_no"]);
    assert_eq!(orders.columns[3].default.as_deref(), Some("'new'"));
    // Unique index -> unique constraint; functional index skipped.
    assert_eq!(
        orders.indexes,
        vec![Index {
            name: "orders_status_total_idx".into(),
            columns: names(&["status", "total"]),
            unique: false,
        }]
    );
    assert_eq!(
        orders.constraints,
        vec![
            Constraint {
                name: "PRIMARY".into(),
                kind: ConstraintKind::PrimaryKey {
                    columns: names(&["region", "order_no"])
                },
            },
            Constraint {
                name: "orders_customer_region_uidx".into(),
                kind: ConstraintKind::Unique {
                    columns: names(&["customer_id", "region"])
                },
            },
            Constraint {
                name: "orders_customer_fk".into(),
                kind: ConstraintKind::ForeignKey {
                    columns: names(&["customer_id"]),
                    ref_schema: None,
                    ref_table: "customers".into(),
                    ref_columns: names(&["id"]),
                },
            },
        ]
    );

    let lines = table(model, "order_lines");
    assert_eq!(
        lines.constraints,
        vec![
            Constraint {
                name: "PRIMARY".into(),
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
                name: "order_lines_qty_check".into(),
                kind: ConstraintKind::Check {
                    expression: "(`qty` > 0)".into(),
                },
            },
        ]
    );
    assert!(lines.indexes.is_empty(), "{:?}", lines.indexes);

    assert_eq!(model.views.len(), 1);
    assert_eq!(model.views[0].name, "big_orders");
    assert!(!model.views[0].materialized);
    assert_eq!(
        model.views[0].definition,
        "select `orders`.`region` AS `region`,`orders`.`order_no` AS `order_no`,`orders`.`total` AS `total` from `orders` where (`orders`.`total` > 100)"
    );
    assert!(model.sequences.is_empty());

    let sigs: Vec<(&str, RoutineKind, &str)> = model
        .routines
        .iter()
        .map(|r| (r.name.as_str(), r.kind, r.signature.as_str()))
        .collect();
    assert_eq!(
        sigs,
        vec![
            (
                "add_tax",
                RoutineKind::Function,
                "add_tax(amount decimal(12,2), rate decimal(4,2)) RETURNS decimal(12,2)"
            ),
            (
                "touch_customer",
                RoutineKind::Procedure,
                "touch_customer(IN cid int, OUT n int)"
            ),
        ]
    );
    assert_eq!(
        model.routines[0].body,
        "CREATE FUNCTION `add_tax`(`amount` decimal(12,2), `rate` decimal(4,2)) RETURNS decimal(12,2)\n    DETERMINISTIC\nRETURN amount * (1 + rate)"
    );
    assert!(
        model.routines[1]
            .body
            .starts_with("CREATE PROCEDURE `touch_customer`(IN `cid` int, OUT `n` int)\nBEGIN"),
        "{}",
        model.routines[1].body
    );

    assert_eq!(model.triggers.len(), 1);
    let trg = &model.triggers[0];
    assert_eq!(
        (trg.name.as_str(), trg.table.as_str()),
        ("orders_status_trg", "orders")
    );
    assert_eq!(
        trg.definition,
        "CREATE TRIGGER `orders_status_trg` BEFORE INSERT ON `orders` FOR EACH ROW\nSET NEW.status = LOWER(NEW.status)"
    );
}
