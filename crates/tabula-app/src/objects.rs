//! Database objects in the explorer: grouping by kind, the DDL of one
//! object, DML templates, and the actions of the explorer's context menu
//! (View DDL, Generate SQL, Edit table…, Drop…), which the workspace hands
//! to [`handle`].

use std::sync::Arc;

use futures::StreamExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::*;
use tabula_core::{Connection, DriverKind, Error};
use tabula_meta::{
    Column as MetaColumn, Constraint, ConstraintKind, DmlTemplates, SchemaObjects,
    Table as MetaTable, generate_dml_templates, generate_drop_table_ddl, generate_table_ddl,
    generate_view_ddl, qual_name,
};
use tabula_sql::{Dialect, TableMeta};

use crate::tools::{ToolContext, dialect_of};
use crate::workspace::Workspace;

/// Kinds of objects the explorer groups a schema's contents by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    Routine,
    Sequence,
    Trigger,
}

impl ObjectKind {
    pub const ALL: [ObjectKind; 6] = [
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::MaterializedView,
        ObjectKind::Routine,
        ObjectKind::Sequence,
        ObjectKind::Trigger,
    ];

    /// Title of the explorer group.
    pub fn group_title(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::MaterializedView => "Materialized views",
            ObjectKind::Routine => "Functions / Procedures",
            ObjectKind::Sequence => "Sequences",
            ObjectKind::Trigger => "Triggers",
        }
    }

    /// Short label (DDL viewer object list).
    pub fn label(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::MaterializedView => "materialized view",
            ObjectKind::Routine => "routine",
            ObjectKind::Sequence => "sequence",
            ObjectKind::Trigger => "trigger",
        }
    }

    /// Stable key, used in explorer node ids.
    pub fn key(self) -> &'static str {
        match self {
            ObjectKind::Table => "tables",
            ObjectKind::View => "views",
            ObjectKind::MaterializedView => "matviews",
            ObjectKind::Routine => "routines",
            ObjectKind::Sequence => "sequences",
            ObjectKind::Trigger => "triggers",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }

    /// Whether `driver` has this kind of object at all.
    pub fn supported_by(self, driver: DriverKind) -> bool {
        match self {
            ObjectKind::Table | ObjectKind::View | ObjectKind::Trigger => true,
            ObjectKind::Routine => driver != DriverKind::Sqlite,
            ObjectKind::MaterializedView | ObjectKind::Sequence => driver == DriverKind::Postgres,
        }
    }
}

/// One object of a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRef {
    /// Set when the explorer shows databases (PostgreSQL "show all").
    pub database: Option<String>,
    pub schema: String,
    pub kind: ObjectKind,
    pub name: String,
    /// Routine signature (overloads share a name) or a trigger's table.
    pub extra: Option<String>,
}

/// What the explorer asks of the workspace.
#[derive(Debug, Clone)]
pub enum ObjectAction {
    ViewDdl(ObjectRef),
    /// Put generated SQL in a new console working in `database`.
    Sql {
        database: Option<String>,
        title: String,
        sql: String,
    },
    /// Open the table designer: an existing table, or a new one.
    EditTable {
        database: Option<String>,
        schema: String,
        table: Option<String>,
    },
    /// Confirm, then drop a table or view.
    Drop(ObjectRef),
    /// Export every row of a table or view to a file.
    Export(ObjectRef),
}

/// An entry of an explorer group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupItem {
    pub name: String,
    pub extra: Option<String>,
    pub label: String,
}

/// Objects of one kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectGroup {
    pub kind: ObjectKind,
    pub items: Vec<GroupItem>,
}

impl ObjectGroup {
    pub fn title(&self) -> String {
        format!("{} ({})", self.kind.group_title(), self.items.len())
    }
}

fn item(name: &str) -> GroupItem {
    GroupItem {
        name: name.to_owned(),
        extra: None,
        label: name.to_owned(),
    }
}

/// Group a schema's objects by kind, in the explorer's order. Tables and
/// views come from the completion catalog (which has their columns); the
/// introspected `objects`, once loaded, tell materialized views apart and
/// add routines, sequences and triggers. Kinds the driver does not have are
/// left out.
pub fn group_objects(
    driver: DriverKind,
    tables: &[TableMeta],
    objects: Option<&SchemaObjects>,
) -> Vec<ObjectGroup> {
    let materialized = |name: &str| {
        objects.is_some_and(|o| o.views.iter().any(|v| v.materialized && v.name == name))
    };
    ObjectKind::ALL
        .into_iter()
        .filter(|k| k.supported_by(driver))
        .map(|kind| {
            let items = match kind {
                ObjectKind::Table => tables
                    .iter()
                    .filter(|t| !t.view)
                    .map(|t| item(&t.name))
                    .collect(),
                ObjectKind::View => tables
                    .iter()
                    .filter(|t| t.view && !materialized(&t.name))
                    .map(|t| item(&t.name))
                    .collect(),
                ObjectKind::MaterializedView => objects
                    .map(|o| {
                        o.views
                            .iter()
                            .filter(|v| v.materialized)
                            .map(|v| item(&v.name))
                            .collect()
                    })
                    .unwrap_or_default(),
                ObjectKind::Routine => objects
                    .map(|o| {
                        o.routines
                            .iter()
                            .map(|r| GroupItem {
                                name: r.name.clone(),
                                extra: Some(r.signature.clone()),
                                label: if r.signature.is_empty() {
                                    r.name.clone()
                                } else {
                                    r.signature.clone()
                                },
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                ObjectKind::Sequence => objects
                    .map(|o| o.sequences.iter().map(|s| item(&s.name)).collect())
                    .unwrap_or_default(),
                ObjectKind::Trigger => objects
                    .map(|o| {
                        o.triggers
                            .iter()
                            .map(|t| GroupItem {
                                name: t.name.clone(),
                                extra: Some(t.table.clone()),
                                label: format!("{}  on {}", t.name, t.table),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            ObjectGroup { kind, items }
        })
        .collect()
}

/// The schema qualifier to write in DDL: none for SQLite's main database.
pub fn ddl_schema(driver: DriverKind, schema: &str) -> Option<&str> {
    match driver {
        DriverKind::Sqlite if schema == "main" || schema.is_empty() => None,
        _ => Some(schema).filter(|s| !s.is_empty()),
    }
}

fn with_semicolon(sql: &str) -> String {
    let t = sql.trim_end();
    if t.ends_with(';') {
        t.to_owned()
    } else {
        format!("{t};")
    }
}

/// The `CREATE` statement(s) of one object, from introspection: a table with
/// its indexes, constraints, comments and triggers; a view's definition; a
/// routine's or trigger's stored text. `None` when it is not in `objects`.
pub fn object_ddl(driver: DriverKind, objects: &SchemaObjects, r: &ObjectRef) -> Option<String> {
    let dialect = dialect_of(driver);
    let schema = ddl_schema(driver, &objects.schema);
    match r.kind {
        ObjectKind::Table => {
            let table = objects.tables.iter().find(|t| t.name == r.name)?;
            let mut out = generate_table_ddl(dialect, schema, table);
            for trigger in objects.triggers.iter().filter(|t| t.table == r.name) {
                out.push_str("\n\n");
                out.push_str(&with_semicolon(&trigger.definition));
            }
            Some(out)
        }
        ObjectKind::View | ObjectKind::MaterializedView => {
            let view = objects.views.iter().find(|v| v.name == r.name)?;
            Some(generate_view_ddl(dialect, schema, view))
        }
        ObjectKind::Routine => {
            let routine = objects
                .routines
                .iter()
                .filter(|x| x.name == r.name)
                .find(|x| r.extra.is_none() || r.extra.as_deref() == Some(x.signature.as_str()))?;
            Some(with_semicolon(&routine.body))
        }
        ObjectKind::Trigger => {
            let trigger = objects
                .triggers
                .iter()
                .filter(|x| x.name == r.name)
                .find(|x| r.extra.is_none() || r.extra.as_deref() == Some(x.table.as_str()))?;
            Some(with_semicolon(&trigger.definition))
        }
        ObjectKind::Sequence => {
            let seq = objects.sequences.iter().find(|s| s.name == r.name)?;
            let target = qual_name(dialect, schema, &seq.name);
            Some(match &seq.data_type {
                Some(t) => format!("CREATE SEQUENCE {target} AS {t};"),
                None => format!("CREATE SEQUENCE {target};"),
            })
        }
    }
}

/// `DROP` statement for a table or view (`None` for other kinds).
pub fn drop_sql(driver: DriverKind, r: &ObjectRef) -> Option<String> {
    let dialect = dialect_of(driver);
    let schema = ddl_schema(driver, &r.schema);
    let target = qual_name(dialect, schema, &r.name);
    match r.kind {
        ObjectKind::Table => Some(generate_drop_table_ddl(dialect, schema, &r.name)),
        ObjectKind::View => Some(format!("DROP VIEW {target};")),
        ObjectKind::MaterializedView => Some(format!("DROP MATERIALIZED VIEW {target};")),
        _ => None,
    }
}

/// A table model from the completion catalog (primary key and column types
/// only), used until the schema has been introspected.
pub fn catalog_table(t: &TableMeta) -> MetaTable {
    let pk: Vec<String> = t
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| c.name.clone())
        .collect();
    MetaTable {
        name: t.name.clone(),
        columns: t
            .columns
            .iter()
            .map(|c| MetaColumn {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                nullable: c.nullable,
                default: None,
                primary_key: c.primary_key,
                auto_increment: false,
                comment: None,
            })
            .collect(),
        indexes: Vec::new(),
        constraints: if pk.is_empty() {
            Vec::new()
        } else {
            vec![Constraint {
                name: String::new(),
                kind: ConstraintKind::PrimaryKey { columns: pk },
            }]
        },
        comment: None,
    }
}

/// Which template "Generate SQL" produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmlKind {
    Select,
    Insert,
    Update,
    Delete,
}

impl DmlKind {
    pub const ALL: [DmlKind; 4] = [
        DmlKind::Select,
        DmlKind::Insert,
        DmlKind::Update,
        DmlKind::Delete,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DmlKind::Select => "SELECT",
            DmlKind::Insert => "INSERT",
            DmlKind::Update => "UPDATE",
            DmlKind::Delete => "DELETE",
        }
    }

    pub fn pick(self, t: DmlTemplates) -> String {
        match self {
            DmlKind::Select => t.select,
            DmlKind::Insert => t.insert,
            DmlKind::Update => t.update,
            DmlKind::Delete => t.delete,
        }
    }
}

/// A DML template for `table` in `schema`.
pub fn dml_sql(driver: DriverKind, schema: &str, table: &MetaTable, kind: DmlKind) -> String {
    kind.pick(generate_dml_templates(
        dialect_of(driver),
        ddl_schema(driver, schema),
        table,
    ))
}

// ----- running DDL ------------------------------------------------------------

/// Run one statement to completion.
pub async fn exec(conn: &dyn Connection, sql: &str) -> Result<(), Error> {
    let mut stream = conn.execute(sql, 100).await?;
    while let Some(event) = stream.next().await {
        event?;
    }
    Ok(())
}

/// Whether `sql` holds nothing but comments and whitespace.
pub fn is_blank(sql: &str, dialect: Dialect) -> bool {
    tabula_sql::Lexer::new(sql, dialect).all(|t| {
        matches!(
            t.kind,
            tabula_sql::TokenKind::Whitespace | tabula_sql::TokenKind::Comment
        )
    })
}

/// Split generated DDL into single statements, dropping comment-only ones.
pub fn statements(sql: &[String], dialect: Dialect) -> Vec<String> {
    sql.iter()
        .flat_map(|s| tabula_sql::split(s, dialect))
        .map(|st| st.text.trim().to_owned())
        .filter(|s| !s.is_empty() && !is_blank(s, dialect))
        .collect()
}

/// Whether `driver` can roll back DDL (MySQL commits each DDL statement).
pub fn transactional_ddl(driver: DriverKind) -> bool {
    driver != DriverKind::MySql
}

/// `sql` without the `-- …` comment lines in front of it.
fn without_leading_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    while rest.starts_with("--") {
        rest = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
    }
    rest
}

fn is_fk_pragma(sql: &str) -> bool {
    without_leading_comments(sql)
        .to_ascii_lowercase()
        .starts_with("pragma foreign_keys")
}

/// Marker of `diff_table`'s SQLite rebuild script (its temporary table).
pub const SQLITE_REBUILD_MARKER: &str = "_tabula_new_";

/// Run DDL statements: in one transaction where the database supports
/// transactional DDL (SQLite's `PRAGMA foreign_keys` statements, which are
/// no-ops inside a transaction, run before / after it), else one by one.
/// On failure returns the statement that failed with the error.
pub async fn run_ddl(
    conn: Arc<dyn Connection>,
    stmts: Vec<String>,
) -> Result<(), Box<(String, Error)>> {
    let driver = conn.kind();
    if !transactional_ddl(driver) {
        for s in &stmts {
            exec(conn.as_ref(), s)
                .await
                .map_err(|e| Box::new((s.clone(), e)))?;
        }
        return Ok(());
    }
    let mut body: &[String] = &stmts;
    let mut before = Vec::new();
    let mut after = Vec::new();
    if driver == DriverKind::Sqlite {
        while let Some((first, rest)) = body.split_first()
            && is_fk_pragma(first)
        {
            before.push(first.clone());
            body = rest;
        }
        while let Some((last, rest)) = body.split_last()
            && is_fk_pragma(last)
        {
            after.insert(0, last.clone());
            body = rest;
        }
        // A rebuild renames the new table over the old one: without the
        // legacy behaviour SQLite re-checks (and fails on) views using it.
        if body.iter().any(|s| s.contains(SQLITE_REBUILD_MARKER)) {
            before.push("PRAGMA legacy_alter_table = ON".to_owned());
            after.push("PRAGMA legacy_alter_table = OFF".to_owned());
        }
    }
    for s in &before {
        exec(conn.as_ref(), s)
            .await
            .map_err(|e| Box::new((s.clone(), e)))?;
    }
    let begin = conn.begin_statement().to_owned();
    exec(conn.as_ref(), &begin)
        .await
        .map_err(|e| Box::new((begin.clone(), e)))?;
    for s in body {
        if let Err(e) = exec(conn.as_ref(), s).await {
            let _ = exec(conn.as_ref(), "ROLLBACK").await;
            for s in &after {
                let _ = exec(conn.as_ref(), s).await;
            }
            return Err(Box::new((s.clone(), e)));
        }
    }
    exec(conn.as_ref(), "COMMIT")
        .await
        .map_err(|e| Box::new(("COMMIT".to_owned(), e)))?;
    for s in &after {
        exec(conn.as_ref(), s)
            .await
            .map_err(|e| Box::new((s.clone(), e)))?;
    }
    Ok(())
}

/// Reload one schema in the explorer and completion caches.
pub fn refresh_schema(ctx: &ToolContext, database: Option<&str>, schema: &str, cx: &mut App) {
    let meta = ctx.databases.update(cx, |d, cx| d.metadata(database, cx));
    let schema = schema.to_owned();
    meta.update(cx, |m, cx| m.refresh_schema(&schema, cx));
}

// ----- workspace side ---------------------------------------------------------

/// Carry out an explorer action.
pub fn handle(
    ws: &mut Workspace,
    action: ObjectAction,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    match action {
        ObjectAction::ViewDdl(r) => crate::ddl_viewer::open_object_ddl(ws, r, window, cx),
        ObjectAction::Sql {
            database,
            title,
            sql,
        } => {
            ws.add_console(Some(title), "", database, window, cx);
            let console = ws.active_console().clone();
            console.update(cx, |c, cx| {
                c.insert_statement(&sql, window, cx);
                c.focus_editor(window, cx);
            });
        }
        ObjectAction::EditTable {
            database,
            schema,
            table,
        } => crate::table_designer::open_designer(ws, database, schema, table, window, cx),
        ObjectAction::Drop(r) => confirm_drop(ws, r, window, cx),
        ObjectAction::Export(r) => {
            let Some(ctx) = ws.tool_context() else {
                return;
            };
            let name = tabula_meta::qual_name(ctx.dialect(), Some(&r.schema), &r.name);
            let sql = format!("SELECT * FROM {name}");
            ws.open_export(sql, r.database, Some(r.name), window, cx);
        }
    }
}

fn confirm_drop(
    ws: &mut Workspace,
    r: ObjectRef,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(ctx) = ws.tool_context() else {
        window.push_notification(Notification::warning("Connect to a database first."), cx);
        return;
    };
    if ctx.source.read_only {
        window.push_notification(
            Notification::warning("The connection is read-only: nothing can be dropped."),
            cx,
        );
        return;
    }
    let Some(sql) = drop_sql(ctx.kind(), &r) else {
        return;
    };
    let this = cx.entity().downgrade();
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let this = this.clone();
        let (ctx, r, sql) = (ctx.clone(), r.clone(), sql.clone());
        let code_bg = cx.theme().muted;
        alert
            .ok_variant(ButtonVariant::Danger)
            .title(format!("Drop {} {}?", r.kind.label(), r.name))
            .description(
                v_flex()
                    .gap_2()
                    .child("This runs the statement below. It cannot be undone.")
                    .child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(code_bg)
                            .font_family("monospace")
                            .child(sql.clone()),
                    ),
            )
            .show_cancel(true)
            .ok_text("Drop")
            .on_ok(move |_, window, cx| {
                let (ctx, r, sql) = (ctx.clone(), r.clone(), sql.clone());
                this.update(cx, |_, cx| run_drop(ctx, r, sql, window, cx))
                    .ok();
                true
            })
    });
}

fn run_drop(
    ctx: ToolContext,
    r: ObjectRef,
    sql: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    cx.spawn_in(window, async move |_, cx| {
        let open_ctx = ctx.clone();
        let database = r.database.clone();
        let stmt = sql.clone();
        let result = crate::runtime::run(async move {
            let conn = open_ctx.open(database).await?;
            exec(conn.as_ref(), &stmt).await
        })
        .await;
        cx.update(|window, cx| {
            let note = match result {
                Ok(()) => {
                    refresh_schema(&ctx, r.database.as_deref(), &r.schema, cx);
                    Notification::success(format!("Dropped {} {}", r.kind.label(), r.name))
                }
                Err(e) => Notification::error(format!("{sql}\n{e}")),
            };
            window.push_notification(note, cx);
        })
        .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{
        Dialect, DmlKind, DriverKind, ObjectGroup, ObjectKind, ObjectRef, SchemaObjects, TableMeta,
        catalog_table, dml_sql, drop_sql, group_objects, object_ddl, statements,
    };
    use tabula_meta::{Routine, RoutineKind, Sequence, Trigger, View};
    use tabula_sql::ColumnMeta;

    fn tm(name: &str, view: bool) -> TableMeta {
        TableMeta {
            name: name.into(),
            view,
            columns: vec![ColumnMeta {
                name: "id".into(),
                type_name: "integer".into(),
                nullable: false,
                primary_key: true,
            }],
        }
    }

    fn objects() -> SchemaObjects {
        SchemaObjects {
            schema: "s".into(),
            tables: vec![catalog_table(&tm("t", false))],
            views: vec![
                View {
                    name: "v".into(),
                    materialized: false,
                    definition: "SELECT 1".into(),
                },
                View {
                    name: "mv".into(),
                    materialized: true,
                    definition: "SELECT 2;".into(),
                },
            ],
            sequences: vec![Sequence {
                name: "seq".into(),
                data_type: Some("bigint".into()),
            }],
            routines: vec![
                Routine {
                    name: "f".into(),
                    kind: RoutineKind::Function,
                    signature: "f(a integer) RETURNS integer".into(),
                    body: "CREATE FUNCTION f(a integer) ...".into(),
                },
                Routine {
                    name: "f".into(),
                    kind: RoutineKind::Function,
                    signature: "f() RETURNS integer".into(),
                    body: "CREATE FUNCTION f() ...".into(),
                },
            ],
            triggers: vec![Trigger {
                name: "trg".into(),
                table: "t".into(),
                definition: "CREATE TRIGGER trg BEFORE INSERT ON t EXECUTE FUNCTION f()".into(),
            }],
        }
    }

    fn obj(kind: ObjectKind, name: &str, extra: Option<&str>) -> ObjectRef {
        ObjectRef {
            database: None,
            schema: "s".into(),
            kind,
            name: name.into(),
            extra: extra.map(str::to_owned),
        }
    }

    #[test]
    fn groups_by_kind_with_counts() {
        let tables = [tm("t", false), tm("v", true), tm("mv", true)];
        let o = objects();
        let groups = group_objects(DriverKind::Postgres, &tables, Some(&o));
        let titles: Vec<String> = groups.iter().map(ObjectGroup::title).collect();
        assert_eq!(
            titles,
            [
                "Tables (1)",
                "Views (1)",
                "Materialized views (1)",
                "Functions / Procedures (2)",
                "Sequences (1)",
                "Triggers (1)"
            ]
        );
        assert_eq!(groups[3].items[1].label, "f() RETURNS integer");
        assert_eq!(groups[5].items[0].label, "trg  on t");

        // Before introspection: matviews count as views.
        let groups = group_objects(DriverKind::Postgres, &tables, None);
        assert_eq!(groups[1].items.len(), 2);
        assert!(groups[2].items.is_empty());

        // Kinds a driver lacks are left out.
        let kinds: Vec<ObjectKind> = group_objects(DriverKind::Sqlite, &tables, None)
            .iter()
            .map(|g| g.kind)
            .collect();
        assert_eq!(
            kinds,
            [ObjectKind::Table, ObjectKind::View, ObjectKind::Trigger]
        );
        assert_eq!(group_objects(DriverKind::MySql, &tables, None).len(), 4);
    }

    #[test]
    fn ddl_of_each_kind() {
        let o = objects();
        let pg = DriverKind::Postgres;
        let t = object_ddl(pg, &o, &obj(ObjectKind::Table, "t", None)).unwrap();
        assert!(t.starts_with("CREATE TABLE \"s\".\"t\""), "{t}");
        assert!(t.ends_with("EXECUTE FUNCTION f();"), "{t}");
        let mv = object_ddl(pg, &o, &obj(ObjectKind::MaterializedView, "mv", None)).unwrap();
        assert_eq!(mv, "CREATE MATERIALIZED VIEW \"s\".\"mv\" AS\nSELECT 2;");
        let f = object_ddl(
            pg,
            &o,
            &obj(ObjectKind::Routine, "f", Some("f() RETURNS integer")),
        )
        .unwrap();
        assert_eq!(f, "CREATE FUNCTION f() ...;");
        let s = object_ddl(pg, &o, &obj(ObjectKind::Sequence, "seq", None)).unwrap();
        assert_eq!(s, "CREATE SEQUENCE \"s\".\"seq\" AS bigint;");
        assert!(object_ddl(pg, &o, &obj(ObjectKind::Table, "nope", None)).is_none());
    }

    #[test]
    fn drop_statements() {
        let r = obj(ObjectKind::Table, "t", None);
        assert_eq!(
            drop_sql(DriverKind::MySql, &r).unwrap(),
            "DROP TABLE `s`.`t`;"
        );
        let mut main = obj(ObjectKind::View, "v", None);
        main.schema = "main".into();
        assert_eq!(
            drop_sql(DriverKind::Sqlite, &main).unwrap(),
            "DROP VIEW \"v\";"
        );
        assert!(drop_sql(DriverKind::Postgres, &obj(ObjectKind::Trigger, "x", None)).is_none());
    }

    #[test]
    fn splits_generated_ddl() {
        let sql = vec![
            "CREATE TABLE t (a int);\nCREATE INDEX i ON t (a);".to_owned(),
            "-- NOTE: nothing to run".to_owned(),
        ];
        assert_eq!(
            statements(&sql, Dialect::Postgres),
            ["CREATE TABLE t (a int)", "CREATE INDEX i ON t (a)"]
        );
    }

    #[test]
    fn pragmas_behind_comments_are_found() {
        assert!(super::is_fk_pragma(
            "-- SQLite cannot ALTER…\nPRAGMA foreign_keys = OFF"
        ));
        assert!(!super::is_fk_pragma("-- x\nCREATE TABLE t (a)"));
    }

    #[test]
    fn dml_from_catalog_uses_key() {
        let t = catalog_table(&tm("t", false));
        assert_eq!(
            dml_sql(DriverKind::Postgres, "public", &t, DmlKind::Delete),
            "DELETE FROM \"public\".\"t\" WHERE \"id\" = $1;"
        );
    }
}
