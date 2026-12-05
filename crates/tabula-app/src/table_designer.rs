//! Table designer tool tab: create a table or change an existing one.
//!
//! The form (columns, indexes, foreign keys, unique and check constraints)
//! is turned into a [`TableSpec`], then into a `tabula_meta::Table`; the
//! live SQL preview is `generate_table_ddl` for a new table and `diff_table`
//! (the `ALTER`s from the introspected table) for an existing one. Apply
//! runs those statements in one transaction where DDL is transactional
//! (PostgreSQL, SQLite) and one by one on MySQL.

use crate::pick;
use std::collections::HashSet;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::DriverKind;
use tabula_meta::{
    Column, Constraint, ConstraintKind, Index, Table, diff_table, generate_table_ddl,
};
use tabula_sql::Dialect;

use crate::objects::{
    SQLITE_REBUILD_MARKER, ddl_schema, refresh_schema, run_ddl, statements, transactional_ddl,
};
use crate::tools::{ToolContext, ToolEvent, dialect_of};
use crate::workspace::Workspace;

// ----- model --------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnSpec {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: String,
    pub primary_key: bool,
    pub auto_increment: bool,
    pub comment: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexSpec {
    pub name: String,
    /// Comma-separated column names.
    pub columns: String,
    pub unique: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForeignKeySpec {
    pub name: String,
    pub columns: String,
    /// `table` or `schema.table`.
    pub ref_table: String,
    pub ref_columns: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UniqueSpec {
    pub name: String,
    pub columns: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckSpec {
    pub name: String,
    pub expression: String,
}

/// What the designer form holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableSpec {
    pub name: String,
    pub comment: String,
    pub columns: Vec<ColumnSpec>,
    pub indexes: Vec<IndexSpec>,
    pub foreign_keys: Vec<ForeignKeySpec>,
    pub uniques: Vec<UniqueSpec>,
    pub checks: Vec<CheckSpec>,
}

fn list(cols: &str) -> Vec<String> {
    cols.split(',')
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .collect()
}

fn opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

impl TableSpec {
    /// The form for an existing table.
    pub fn from_table(t: &Table) -> Self {
        let mut spec = TableSpec {
            name: t.name.clone(),
            comment: t.comment.clone().unwrap_or_default(),
            columns: t
                .columns
                .iter()
                .map(|c| ColumnSpec {
                    name: c.name.clone(),
                    type_name: c.type_name.clone(),
                    nullable: c.nullable,
                    default: c.default.clone().unwrap_or_default(),
                    primary_key: c.primary_key,
                    auto_increment: c.auto_increment,
                    comment: c.comment.clone().unwrap_or_default(),
                })
                .collect(),
            indexes: t
                .indexes
                .iter()
                .map(|i| IndexSpec {
                    name: i.name.clone(),
                    columns: i.columns.join(", "),
                    unique: i.unique,
                })
                .collect(),
            ..Default::default()
        };
        let pk = tabula_meta::primary_key_columns(t);
        for col in &mut spec.columns {
            col.primary_key = pk.contains(&col.name);
        }
        for c in &t.constraints {
            match &c.kind {
                ConstraintKind::PrimaryKey { .. } => {}
                ConstraintKind::Unique { columns } => spec.uniques.push(UniqueSpec {
                    name: c.name.clone(),
                    columns: columns.join(", "),
                }),
                ConstraintKind::ForeignKey {
                    columns,
                    ref_schema,
                    ref_table,
                    ref_columns,
                } => spec.foreign_keys.push(ForeignKeySpec {
                    name: c.name.clone(),
                    columns: columns.join(", "),
                    ref_table: match ref_schema {
                        Some(s) => format!("{s}.{ref_table}"),
                        None => ref_table.clone(),
                    },
                    ref_columns: ref_columns.join(", "),
                }),
                ConstraintKind::Check { expression } => spec.checks.push(CheckSpec {
                    name: c.name.clone(),
                    expression: expression.clone(),
                }),
            }
        }
        spec
    }

    /// The table this form describes. `original` (the table being edited)
    /// keeps the primary key's name and key order when its columns did not
    /// change. Rows left completely empty are ignored.
    pub fn to_table(&self, original: Option<&Table>) -> Result<Table, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("The table needs a name.".into());
        }
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        for (i, c) in self.columns.iter().enumerate() {
            let cname = c.name.trim();
            let ctype = c.type_name.trim();
            if cname.is_empty() && ctype.is_empty() {
                continue;
            }
            if cname.is_empty() {
                return Err(format!("Column {} needs a name.", i + 1));
            }
            if ctype.is_empty() {
                return Err(format!("Column {cname} needs a type."));
            }
            if !seen.insert(cname.to_owned()) {
                return Err(format!("Column {cname} appears twice."));
            }
            columns.push(Column {
                name: cname.to_owned(),
                type_name: ctype.to_owned(),
                nullable: c.nullable && !c.primary_key,
                default: opt(&c.default),
                primary_key: c.primary_key,
                auto_increment: c.auto_increment,
                comment: opt(&c.comment),
            });
        }
        if columns.is_empty() {
            return Err("Add at least one column.".into());
        }
        let known = |cols: &[String], what: &str| -> Result<(), String> {
            if cols.is_empty() {
                return Err(format!("{what} needs at least one column."));
            }
            match cols.iter().find(|c| !seen.contains(c.as_str())) {
                Some(c) => Err(format!("{what}: there is no column {c}.")),
                None => Ok(()),
            }
        };

        let mut constraints = Vec::new();
        let pk: Vec<String> = columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.clone())
            .collect();
        if !pk.is_empty() {
            let old = original.and_then(|t| {
                t.constraints.iter().find_map(|c| match &c.kind {
                    ConstraintKind::PrimaryKey { columns } => Some((c.name.clone(), columns)),
                    _ => None,
                })
            });
            let same_set =
                |cols: &Vec<String>| cols.len() == pk.len() && cols.iter().all(|c| pk.contains(c));
            let (pk_name, pk_cols) = match old {
                Some((n, cols)) if same_set(cols) => (n, cols.clone()),
                Some((n, _)) => (n, pk),
                None => (String::new(), pk),
            };
            constraints.push(Constraint {
                name: pk_name,
                kind: ConstraintKind::PrimaryKey { columns: pk_cols },
            });
        }
        for u in &self.uniques {
            if u.name.trim().is_empty() && u.columns.trim().is_empty() {
                continue;
            }
            let cols = list(&u.columns);
            known(&cols, "Unique constraint")?;
            constraints.push(Constraint {
                name: u.name.trim().to_owned(),
                kind: ConstraintKind::Unique { columns: cols },
            });
        }
        for fk in &self.foreign_keys {
            if [&fk.name, &fk.columns, &fk.ref_table, &fk.ref_columns]
                .iter()
                .all(|s| s.trim().is_empty())
            {
                continue;
            }
            let cols = list(&fk.columns);
            known(&cols, "Foreign key")?;
            let target = fk.ref_table.trim();
            if target.is_empty() {
                return Err("A foreign key needs a target table.".into());
            }
            let (ref_schema, ref_table) = match target.split_once('.') {
                Some((s, t)) => (Some(s.trim().to_owned()), t.trim().to_owned()),
                None => (None, target.to_owned()),
            };
            let ref_columns = list(&fk.ref_columns);
            if !ref_columns.is_empty() && ref_columns.len() != cols.len() {
                return Err(format!(
                    "Foreign key to {target}: {} column(s) reference {} column(s).",
                    cols.len(),
                    ref_columns.len()
                ));
            }
            constraints.push(Constraint {
                name: fk.name.trim().to_owned(),
                kind: ConstraintKind::ForeignKey {
                    columns: cols,
                    ref_schema,
                    ref_table,
                    ref_columns,
                },
            });
        }
        for ch in &self.checks {
            if ch.name.trim().is_empty() && ch.expression.trim().is_empty() {
                continue;
            }
            let expression = ch.expression.trim();
            if expression.is_empty() {
                return Err("A check constraint needs an expression.".into());
            }
            constraints.push(Constraint {
                name: ch.name.trim().to_owned(),
                kind: ConstraintKind::Check {
                    expression: expression.to_owned(),
                },
            });
        }

        let mut indexes = Vec::new();
        for ix in &self.indexes {
            if ix.name.trim().is_empty() && ix.columns.trim().is_empty() {
                continue;
            }
            let cols = list(&ix.columns);
            known(&cols, "Index")?;
            let iname = match ix.name.trim() {
                "" => format!("{name}_{}_idx", cols.join("_")),
                n => n.to_owned(),
            };
            indexes.push(Index {
                name: iname,
                columns: cols,
                unique: ix.unique,
            });
        }

        Ok(Table {
            name: name.to_owned(),
            columns,
            indexes,
            constraints,
            comment: opt(&self.comment),
        })
    }
}

/// The statements that create (`original` = `None`) or alter the table.
pub fn preview_statements(
    driver: DriverKind,
    schema: &str,
    original: Option<&Table>,
    spec: &TableSpec,
) -> Result<Vec<String>, String> {
    let table = spec.to_table(original)?;
    let dialect = dialect_of(driver);
    let schema = ddl_schema(driver, schema);
    Ok(match original {
        None => vec![generate_table_ddl(dialect, schema, &table)],
        Some(old) => diff_table(dialect, schema, old, &table),
    })
}

/// SQLite rebuilds a table to alter it, which drops its triggers: add their
/// `CREATE TRIGGER` statements back (before foreign keys are re-enabled).
pub fn recreate_triggers(mut stmts: Vec<String>, triggers: &[String]) -> Vec<String> {
    if triggers.is_empty() || !stmts.iter().any(|s| s.contains(SQLITE_REBUILD_MARKER)) {
        return stmts;
    }
    let at = stmts
        .iter()
        .rposition(|s| s.contains("PRAGMA foreign_keys = ON"))
        .unwrap_or(stmts.len());
    let create: Vec<String> = triggers
        .iter()
        .map(|t| {
            let t = t.trim_end();
            if t.ends_with(';') {
                t.to_owned()
            } else {
                format!("{t};")
            }
        })
        .collect();
    stmts.splice(at..at, create);
    stmts
}

// ----- opening ------------------------------------------------------------------

/// Open the designer on `table` of `schema`, or on a new table.
pub fn open_designer(
    ws: &mut Workspace,
    database: Option<String>,
    schema: String,
    table: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(ctx) = ws.tool_context() else {
        window.push_notification(Notification::warning("Connect to a database first."), cx);
        return;
    };
    let (key, title) = match &table {
        Some(t) => (
            format!(
                "designer\u{1f}{}\u{1f}{schema}\u{1f}{t}",
                database.as_deref().unwrap_or_default()
            ),
            format!("Design: {t}"),
        ),
        None => {
            let n = NEW_TABLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (format!("designer-new-{n}"), "New table".to_owned())
        }
    };
    ws.open_tool(key, title, window, cx, move |window, cx| {
        cx.new(|cx| TableDesigner::new(ctx, database, schema, table, window, cx))
    });
}

static NEW_TABLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// Tools menu: a new table in the current schema.
pub fn open_new_table(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(ctx) = ws.tool_context() else {
        window.push_notification(Notification::warning("Connect to a database first."), cx);
        return;
    };
    let meta = ctx.databases.read(cx).default_metadata();
    let catalog = meta.read(cx).catalog();
    let schema = catalog
        .default_schema
        .clone()
        .or_else(|| catalog.schemas.first().map(|s| s.name.clone()))
        .unwrap_or_default();
    open_designer(ws, None, schema, None, window, cx);
}

// ----- view ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Columns,
    Indexes,
    ForeignKeys,
    Uniques,
    Checks,
}

impl Section {
    const ALL: [Section; 5] = [
        Section::Columns,
        Section::Indexes,
        Section::ForeignKeys,
        Section::Uniques,
        Section::Checks,
    ];

    fn title(self) -> &'static str {
        match self {
            Section::Columns => "Columns",
            Section::Indexes => "Indexes",
            Section::ForeignKeys => "Foreign keys",
            Section::Uniques => "Unique constraints",
            Section::Checks => "Check constraints",
        }
    }

    /// Text inputs: placeholder and width (`None` = takes the rest).
    fn inputs(self) -> &'static [(&'static str, Option<f32>)] {
        match self {
            Section::Columns => &[
                ("name", Some(150.)),
                ("type", Some(170.)),
                ("default", Some(170.)),
                ("comment", None),
            ],
            Section::Indexes => &[("name (optional)", Some(200.)), ("columns: a, b", None)],
            Section::ForeignKeys => &[
                ("name (optional)", Some(160.)),
                ("columns: a, b", Some(150.)),
                ("target table", Some(160.)),
                ("target columns", None),
            ],
            Section::Uniques => &[("name (optional)", Some(200.)), ("columns: a, b", None)],
            Section::Checks => &[("name (optional)", Some(200.)), ("expression", None)],
        }
    }

    fn flags(self) -> &'static [&'static str] {
        match self {
            Section::Columns => &["NULL", "PK", "Auto inc."],
            Section::Indexes => &["Unique"],
            _ => &[],
        }
    }
}

struct Row {
    inputs: Vec<Entity<InputState>>,
    flags: Vec<bool>,
    _subscriptions: Vec<Subscription>,
}

impl Row {
    fn text(&self, i: usize, cx: &App) -> String {
        self.inputs[i].read(cx).value().to_string()
    }
}

pub struct TableDesigner {
    ctx: ToolContext,
    database: Option<String>,
    schema: String,
    /// The table as introspected (editing), `None` for a new table.
    original: Option<Table>,
    /// SQLite: `CREATE TRIGGER` statements of the table (a rebuild drops them).
    triggers: Vec<String>,
    /// Name of the table being loaded.
    loading: Option<String>,
    name: Entity<InputState>,
    comment: Entity<InputState>,
    rows: Vec<(Section, Vec<Row>)>,
    preview: Entity<EditorState>,
    /// Statements the preview shows (what Apply runs).
    planned: Result<Vec<String>, String>,
    applying: bool,
    message: Option<(bool, String)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for TableDesigner {}

impl TableDesigner {
    pub fn new(
        ctx: ToolContext,
        database: Option<String>,
        schema: String,
        table: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("table name"));
        let comment = cx.new(|cx| InputState::new(window, cx).placeholder("table comment"));
        let preview = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        let subscriptions = vec![
            cx.subscribe_in(&name, window, Self::on_input),
            cx.subscribe_in(&comment, window, Self::on_input),
        ];
        let mut this = Self {
            ctx,
            database,
            schema,
            original: None,
            triggers: Vec::new(),
            loading: table.clone(),
            name,
            comment,
            rows: Section::ALL.iter().map(|s| (*s, Vec::new())).collect(),
            preview,
            planned: Ok(Vec::new()),
            applying: false,
            message: None,
            _subscriptions: subscriptions,
        };
        match table {
            Some(t) => this.load(t, window, cx),
            None => {
                let pk_type = match this.ctx.kind() {
                    DriverKind::Postgres => "bigint",
                    DriverKind::MySql => "BIGINT",
                    DriverKind::Sqlite => "INTEGER",
                };
                this.add_row(
                    Section::Columns,
                    &["id", pk_type, "", ""],
                    &[false, true, true],
                    window,
                    cx,
                );
                this.add_row(Section::Columns, &[], &[], window, cx);
                this.update_preview(window, cx);
                let name = this.name.clone();
                window.defer(cx, move |window, cx| {
                    name.update(cx, |i, cx| i.focus(window, cx))
                });
            }
        }
        this
    }

    fn on_input(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            self.update_preview(window, cx);
        }
    }

    /// Read the table again from the server and reset the form.
    fn load(&mut self, table: String, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = Some(table.clone());
        self.message = None;
        cx.notify();
        let (ctx, database, schema) =
            (self.ctx.clone(), self.database.clone(), self.schema.clone());
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::runtime::run(async move {
                let conn = ctx.open(database).await?;
                let found =
                    tabula_introspect::introspect_table(conn.as_ref(), &schema, &table).await?;
                let triggers = if conn.kind() == DriverKind::Sqlite {
                    tabula_introspect::introspect_schema(conn.as_ref(), &schema)
                        .await?
                        .triggers
                        .into_iter()
                        .filter(|t| t.table == table)
                        .map(|t| t.definition)
                        .collect()
                } else {
                    Vec::new()
                };
                Ok(found.map(|t| (t, triggers)))
            })
            .await;
            this.update_in(cx, |this, window, cx| {
                let name = this.loading.take().unwrap_or_default();
                match result {
                    Ok(Some((t, triggers))) => {
                        this.triggers = triggers;
                        this.set_table(t, window, cx)
                    }
                    Ok(None) => this.message = Some((false, format!("Table {name} not found."))),
                    Err(e) => this.message = Some((false, format!("Cannot read {name}: {e}"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_table(&mut self, table: Table, window: &mut Window, cx: &mut Context<Self>) {
        let spec = TableSpec::from_table(&table);
        self.original = Some(table);
        self.name
            .update(cx, |i, cx| i.set_value(spec.name.clone(), window, cx));
        self.comment
            .update(cx, |i, cx| i.set_value(spec.comment.clone(), window, cx));
        for (_, rows) in &mut self.rows {
            rows.clear();
        }
        for c in &spec.columns {
            self.add_row(
                Section::Columns,
                &[&c.name, &c.type_name, &c.default, &c.comment],
                &[c.nullable, c.primary_key, c.auto_increment],
                window,
                cx,
            );
        }
        for i in &spec.indexes {
            self.add_row(
                Section::Indexes,
                &[&i.name, &i.columns],
                &[i.unique],
                window,
                cx,
            );
        }
        for f in &spec.foreign_keys {
            self.add_row(
                Section::ForeignKeys,
                &[&f.name, &f.columns, &f.ref_table, &f.ref_columns],
                &[],
                window,
                cx,
            );
        }
        for u in &spec.uniques {
            self.add_row(Section::Uniques, &[&u.name, &u.columns], &[], window, cx);
        }
        for c in &spec.checks {
            self.add_row(Section::Checks, &[&c.name, &c.expression], &[], window, cx);
        }
        self.update_preview(window, cx);
    }

    fn rows_mut(&mut self, section: Section) -> &mut Vec<Row> {
        &mut self
            .rows
            .iter_mut()
            .find(|(s, _)| *s == section)
            .expect("every section has rows")
            .1
    }

    fn rows(&self, section: Section) -> &[Row] {
        &self
            .rows
            .iter()
            .find(|(s, _)| *s == section)
            .expect("every section has rows")
            .1
    }

    fn add_row(
        &mut self,
        section: Section,
        values: &[&str],
        flags: &[bool],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut inputs = Vec::new();
        let mut subscriptions = Vec::new();
        for (i, (placeholder, _)) in section.inputs().iter().enumerate() {
            let value = values.get(i).copied().unwrap_or_default().to_owned();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(*placeholder)
                    .default_value(value)
            });
            subscriptions.push(cx.subscribe_in(&input, window, Self::on_input));
            inputs.push(input);
        }
        let flags = (0..section.flags().len())
            .map(|i| {
                flags
                    .get(i)
                    .copied()
                    .unwrap_or(section == Section::Columns && i == 0)
            })
            .collect();
        self.rows_mut(section).push(Row {
            inputs,
            flags,
            _subscriptions: subscriptions,
        });
    }

    fn spec(&self, cx: &App) -> TableSpec {
        let text = |s: Section| -> Vec<Vec<String>> {
            self.rows(s)
                .iter()
                .map(|r| (0..r.inputs.len()).map(|i| r.text(i, cx)).collect())
                .collect()
        };
        let flags = |s: Section| -> Vec<Vec<bool>> {
            self.rows(s).iter().map(|r| r.flags.clone()).collect()
        };
        TableSpec {
            name: self.name.read(cx).value().to_string(),
            comment: self.comment.read(cx).value().to_string(),
            columns: text(Section::Columns)
                .into_iter()
                .zip(flags(Section::Columns))
                .map(|(t, f)| ColumnSpec {
                    name: t[0].clone(),
                    type_name: t[1].clone(),
                    default: t[2].clone(),
                    comment: t[3].clone(),
                    nullable: f[0],
                    primary_key: f[1],
                    auto_increment: f[2],
                })
                .collect(),
            indexes: text(Section::Indexes)
                .into_iter()
                .zip(flags(Section::Indexes))
                .map(|(t, f)| IndexSpec {
                    name: t[0].clone(),
                    columns: t[1].clone(),
                    unique: f[0],
                })
                .collect(),
            foreign_keys: text(Section::ForeignKeys)
                .into_iter()
                .map(|t| ForeignKeySpec {
                    name: t[0].clone(),
                    columns: t[1].clone(),
                    ref_table: t[2].clone(),
                    ref_columns: t[3].clone(),
                })
                .collect(),
            uniques: text(Section::Uniques)
                .into_iter()
                .map(|t| UniqueSpec {
                    name: t[0].clone(),
                    columns: t[1].clone(),
                })
                .collect(),
            checks: text(Section::Checks)
                .into_iter()
                .map(|t| CheckSpec {
                    name: t[0].clone(),
                    expression: t[1].clone(),
                })
                .collect(),
        }
    }

    fn dialect(&self) -> Dialect {
        dialect_of(self.ctx.kind())
    }

    fn update_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading.is_some() {
            return;
        }
        let spec = self.spec(cx);
        self.planned =
            preview_statements(self.ctx.kind(), &self.schema, self.original.as_ref(), &spec)
                .map(|stmts| recreate_triggers(stmts, &self.triggers));
        let text = match &self.planned {
            Ok(stmts) if stmts.is_empty() => "-- No changes.".to_owned(),
            Ok(stmts) => {
                let mut text = stmts.join("\n");
                if !transactional_ddl(self.ctx.kind()) {
                    text = format!(
                        "-- MySQL commits each DDL statement: they run one by one, without a transaction.\n{text}"
                    );
                }
                text
            }
            Err(e) => format!("-- {e}"),
        };
        self.preview
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(planned) = self.planned.clone() else {
            return;
        };
        let stmts = statements(&planned, self.dialect());
        if stmts.is_empty() || self.applying {
            return;
        }
        let new_name = self.name.read(cx).value().trim().to_owned();
        self.applying = true;
        self.message = None;
        cx.notify();
        let (ctx, database) = (self.ctx.clone(), self.database.clone());
        cx.spawn_in(window, async move |this, cx| {
            let open = ctx.clone();
            let db = database.clone();
            let result = crate::runtime::run(async move {
                let conn = open.open(db).await?;
                Ok(run_ddl(conn, stmts).await)
            })
            .await;
            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                let transactional = transactional_ddl(this.ctx.kind());
                match result {
                    Ok(Ok(())) => {
                        this.message = Some((true, "Applied.".into()));
                        refresh_schema(&this.ctx, this.database.as_deref(), &this.schema, cx);
                        window.push_notification(
                            Notification::success(format!("Table {new_name} saved")),
                            cx,
                        );
                        cx.emit(ToolEvent::TitleChanged(
                            format!("Design: {new_name}").into(),
                        ));
                        this.load(new_name.clone(), window, cx);
                    }
                    Ok(Err(failure)) => {
                        let (stmt, e) = *failure;
                        let what = if transactional {
                            "Nothing was changed (rolled back)."
                        } else {
                            "Statements before it were applied."
                        };
                        this.message = Some((false, format!("{e}\nin: {stmt}\n{what}")));
                        if !transactional {
                            refresh_schema(&this.ctx, this.database.as_deref(), &this.schema, cx);
                        }
                    }
                    Err(e) => this.message = Some((false, e.to_string())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn remove_row(
        &mut self,
        section: Section,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.rows_mut(section);
        if ix < rows.len() {
            rows.remove(ix);
        }
        self.update_preview(window, cx);
    }

    fn move_row(&mut self, ix: usize, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows_mut(Section::Columns);
        let other = if up { ix.checked_sub(1) } else { Some(ix + 1) };
        if let Some(other) = other.filter(|o| *o < rows.len()) {
            rows.swap(ix, other);
            self.update_preview(window, cx);
        }
    }

    fn render_section(&self, section: Section, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let s_ix = Section::ALL.iter().position(|s| *s == section).unwrap_or(0);
        let header = h_flex()
            .gap_2()
            .text_xs()
            .text_color(muted)
            .pl_1()
            .children(section.inputs().iter().map(|(label, width)| {
                let label = label.split(" (").next().unwrap_or(label).to_owned();
                match width {
                    Some(w) => div().w(px(*w)).child(label),
                    None => div().flex_1().child(label),
                }
            }))
            .children(
                section
                    .flags()
                    .iter()
                    .map(|f| div().w(px(64.)).child(f.to_string())),
            )
            .child(div().w(px(if section == Section::Columns {
                84.
            } else {
                28.
            })));
        let dialect = self.dialect();
        let rows = self.rows(section).iter().enumerate().map(|(r_ix, row)| {
            let id = s_ix * 10_000 + r_ix;
            h_flex()
                .gap_2()
                .children(row.inputs.iter().zip(section.inputs()).enumerate().map(
                    |(i_ix, (input, (_, width)))| {
                        let field = Input::new(input).small();
                        let cell = match width {
                            Some(w) => div().w(px(*w)),
                            None => div().flex_1(),
                        };
                        // Column type and default: pick a common one or type any.
                        let source = (section == Section::Columns)
                            .then(|| match i_ix {
                                1 => Some(("Pick a type", pick::column_types(dialect))),
                                2 => Some(("Pick a default", pick::column_defaults(dialect))),
                                _ => None,
                            })
                            .flatten();
                        match source {
                            Some((tooltip, source)) => cell.child(pick::input(
                                ("designer-pick", id * 10 + i_ix),
                                input,
                                tooltip,
                                source,
                            )),
                            None => cell.child(field),
                        }
                    },
                ))
                .children(row.flags.iter().enumerate().map(|(f_ix, checked)| {
                    let checked = *checked;
                    div().w(px(64.)).child(
                        Checkbox::new(("designer-flag", id * 10 + f_ix))
                            .small()
                            .checked(checked)
                            .on_click(cx.listener(move |this, value: &bool, window, cx| {
                                if let Some(row) = this.rows_mut(section).get_mut(r_ix) {
                                    row.flags[f_ix] = *value;
                                    // A key column is never NULL.
                                    if section == Section::Columns && f_ix == 1 && *value {
                                        row.flags[0] = false;
                                    }
                                }
                                this.update_preview(window, cx);
                            })),
                    )
                }))
                .when(section == Section::Columns, |this| {
                    this.child(
                        Button::new(("designer-up", id))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.move_row(r_ix, true, window, cx)
                            })),
                    )
                    .child(
                        Button::new(("designer-down", id))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ArrowDown)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.move_row(r_ix, false, window, cx)
                            })),
                    )
                })
                .child(
                    Button::new(("designer-remove", id))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Trash)
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.remove_row(section, r_ix, window, cx)
                        })),
                )
        });
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(section.title()))
                    .child(
                        Button::new(("designer-add", s_ix))
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label("Add")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_row(section, &[], &[], window, cx);
                                if let Some(input) =
                                    this.rows(section).last().map(|r| r.inputs[0].clone())
                                {
                                    window.defer(cx, move |window, cx| {
                                        input.update(cx, |i, cx| i.focus(window, cx))
                                    });
                                }
                                this.update_preview(window, cx);
                            })),
                    ),
            )
            .when(!self.rows(section).is_empty(), |this| this.child(header))
            .children(rows)
    }
}

impl Render for TableDesigner {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let editing = self.original.is_some();
        let read_only = self.ctx.source.read_only;
        let can_apply = !read_only
            && !self.applying
            && self.loading.is_none()
            && self.planned.as_ref().is_ok_and(|s| !s.is_empty());
        let target = match ddl_schema(self.ctx.kind(), &self.schema) {
            Some(s) => format!("in {s}"),
            None => String::new(),
        };
        let sections: Vec<AnyElement> = Section::ALL
            .iter()
            .map(|s| self.render_section(*s, cx).into_any_element())
            .collect();
        v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_semibold().child(if editing {
                        "Edit table"
                    } else {
                        "New table"
                    }))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(target),
                    )
                    .child(div().w(px(200.)).child(Input::new(&self.name).small()))
                    .child(div().flex_1().child(Input::new(&self.comment).small()))
                    .when(editing, |this| {
                        this.child(
                            Button::new("designer-reload")
                                .small()
                                .ghost()
                                .icon(IconName::RefreshCw)
                                .tooltip("Discard changes and read the table again")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(t) = this.original.as_ref().map(|t| t.name.clone())
                                    {
                                        this.load(t, window, cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("designer-apply")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label(if self.applying {
                                "Applying…"
                            } else {
                                "Apply"
                            })
                            .tooltip(if read_only {
                                "The connection is read-only"
                            } else {
                                "Run the SQL preview"
                            })
                            .disabled(!can_apply)
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    ),
            )
            .when_some(self.loading.clone(), |this, t| {
                this.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!("Reading {t}…")),
                )
            })
            .when_some(self.message.clone(), |this, (ok, msg)| {
                this.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_sm()
                        .text_color(if ok { theme.success } else { theme.danger })
                        .child(msg),
                )
            })
            .child(
                div()
                    .id("designer-form")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(v_flex().gap_4().p_3().children(sections)),
            )
            .child(
                v_flex()
                    .h(px(220.))
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .px_3()
                            .py_1()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child("SQL preview"))
                            .child(div().flex_1())
                            .child(
                                Button::new("designer-copy")
                                    .small()
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .label("Copy")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let text = this.preview.read(cx).value().to_string();
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    })),
                            )
                            .child(
                                Button::new("designer-console")
                                    .small()
                                    .ghost()
                                    .icon(IconName::SquareTerminal)
                                    .label("Open in console")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let sql = this.preview.read(cx).value().to_string();
                                        cx.emit(ToolEvent::OpenInConsole {
                                            title: Some("Table DDL".into()),
                                            sql,
                                            run: false,
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .px_2()
                            .pb_2()
                            .child(Editor::new(&self.preview).readonly(true).h_full()),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CheckSpec, ColumnSpec, ConstraintKind, DriverKind, ForeignKeySpec, IndexSpec, TableSpec,
        preview_statements, recreate_triggers,
    };

    fn col(name: &str, ty: &str) -> ColumnSpec {
        ColumnSpec {
            name: name.into(),
            type_name: ty.into(),
            nullable: true,
            ..Default::default()
        }
    }

    fn spec() -> TableSpec {
        TableSpec {
            name: "orders".into(),
            comment: "Customer orders".into(),
            columns: vec![
                ColumnSpec {
                    primary_key: true,
                    auto_increment: true,
                    nullable: true, // ignored: key columns are NOT NULL
                    ..col("id", "bigint")
                },
                ColumnSpec {
                    nullable: false,
                    default: "0".into(),
                    comment: "in cents".into(),
                    ..col("total", "integer")
                },
                col("customer_id", "bigint"),
                ColumnSpec::default(), // empty row: ignored
            ],
            indexes: vec![IndexSpec {
                name: String::new(),
                columns: "customer_id".into(),
                unique: false,
            }],
            foreign_keys: vec![ForeignKeySpec {
                name: "orders_customer_fk".into(),
                columns: "customer_id".into(),
                ref_table: "customers".into(),
                ref_columns: "id".into(),
            }],
            uniques: vec![],
            checks: vec![CheckSpec {
                name: "orders_total_check".into(),
                expression: "total >= 0".into(),
            }],
        }
    }

    #[test]
    fn new_table_sql() {
        let sql = preview_statements(DriverKind::Postgres, "public", None, &spec()).unwrap();
        assert_eq!(sql.len(), 1);
        let sql = &sql[0];
        assert!(sql.contains("CREATE TABLE \"public\".\"orders\""), "{sql}");
        assert!(
            sql.contains("\"id\" bigint NOT NULL GENERATED BY DEFAULT AS IDENTITY"),
            "{sql}"
        );
        assert!(
            sql.contains("\"total\" integer NOT NULL DEFAULT 0"),
            "{sql}"
        );
        assert!(sql.contains("PRIMARY KEY (\"id\")"), "{sql}");
        assert!(sql.contains(
            "CONSTRAINT \"orders_customer_fk\" FOREIGN KEY (\"customer_id\") REFERENCES \"public\".\"customers\" (\"id\")"
        ), "{sql}");
        assert!(sql.contains("CHECK (total >= 0)"), "{sql}");
        assert!(sql.contains(
            "CREATE INDEX \"orders_customer_id_idx\" ON \"public\".\"orders\" (\"customer_id\");"
        ), "{sql}");
        assert!(sql.contains("COMMENT ON COLUMN \"public\".\"orders\".\"total\" IS 'in cents';"));

        let my = preview_statements(DriverKind::MySql, "shop", None, &spec()).unwrap();
        assert!(
            my[0].contains("`id` bigint NOT NULL AUTO_INCREMENT"),
            "{}",
            my[0]
        );
        assert!(my[0].contains("COMMENT = 'Customer orders'"));

        let lite = preview_statements(DriverKind::Sqlite, "main", None, &spec()).unwrap();
        assert!(lite[0].contains("CREATE TABLE \"orders\""), "{}", lite[0]);
        assert!(
            lite[0].contains("\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT"),
            "{}",
            lite[0]
        );
    }

    #[test]
    fn edit_round_trip_has_no_changes_then_alters() {
        let original = spec().to_table(None).unwrap();
        let mut s = TableSpec::from_table(&original);
        assert!(
            preview_statements(DriverKind::Postgres, "public", Some(&original), &s)
                .unwrap()
                .is_empty()
        );
        s.columns.push(col("note", "text"));
        s.columns[1].default = "1".into();
        s.indexes.clear();
        let sql = preview_statements(DriverKind::Postgres, "public", Some(&original), &s).unwrap();
        let all = sql.join("\n");
        assert!(all.contains("ADD COLUMN \"note\" text"), "{all}");
        assert!(
            all.contains("ALTER COLUMN \"total\" SET DEFAULT 1"),
            "{all}"
        );
        assert!(
            all.contains("DROP INDEX \"public\".\"orders_customer_id_idx\""),
            "{all}"
        );
    }

    #[test]
    fn primary_key_name_and_order_are_kept() {
        let mut original = spec().to_table(None).unwrap();
        original.constraints[0].name = "orders_pk".into();
        let s = TableSpec::from_table(&original);
        let t = s.to_table(Some(&original)).unwrap();
        assert_eq!(t.constraints[0].name, "orders_pk");
    }

    #[test]
    fn sqlite_rebuild_keeps_triggers() {
        let original = spec().to_table(None).unwrap();
        let mut s = TableSpec::from_table(&original);
        s.columns[1].type_name = "bigint".into();
        let stmts = preview_statements(DriverKind::Sqlite, "main", Some(&original), &s).unwrap();
        let trigger = "CREATE TRIGGER t AFTER INSERT ON orders BEGIN SELECT 1; END".to_owned();
        let out = recreate_triggers(stmts.clone(), std::slice::from_ref(&trigger));
        assert_eq!(out.len(), stmts.len() + 1);
        let at = out
            .iter()
            .position(|x| x.starts_with("CREATE TRIGGER"))
            .unwrap();
        assert!(
            out[at + 1..]
                .iter()
                .any(|x| x.contains("PRAGMA foreign_keys = ON"))
        );
        // In-place changes keep triggers: nothing added.
        let mut s = TableSpec::from_table(&original);
        s.columns.push(col("x", "text"));
        let stmts = preview_statements(DriverKind::Sqlite, "main", Some(&original), &s).unwrap();
        assert_eq!(recreate_triggers(stmts.clone(), &[trigger]), stmts);
    }

    #[test]
    fn validation_errors() {
        let mut s = spec();
        s.name = " ".into();
        assert_eq!(s.to_table(None).unwrap_err(), "The table needs a name.");
        let mut s = spec();
        s.columns.push(col("total", "int"));
        assert_eq!(s.to_table(None).unwrap_err(), "Column total appears twice.");
        let mut s = spec();
        s.columns[2].type_name.clear();
        assert_eq!(
            s.to_table(None).unwrap_err(),
            "Column customer_id needs a type."
        );
        let mut s = spec();
        s.indexes[0].columns = "nope".into();
        assert_eq!(
            s.to_table(None).unwrap_err(),
            "Index: there is no column nope."
        );
        let mut s = spec();
        s.foreign_keys[0].ref_columns = "a, b".into();
        assert!(
            s.to_table(None)
                .unwrap_err()
                .contains("1 column(s) reference 2")
        );
        let mut s = spec();
        s.columns.clear();
        assert_eq!(s.to_table(None).unwrap_err(), "Add at least one column.");
    }

    #[test]
    fn foreign_key_to_other_schema() {
        let mut s = spec();
        s.foreign_keys[0].ref_table = "crm.customers".into();
        let t = s.to_table(None).unwrap();
        let fk = t
            .constraints
            .iter()
            .find_map(|c| match &c.kind {
                ConstraintKind::ForeignKey {
                    ref_schema,
                    ref_table,
                    ..
                } => Some((ref_schema.clone(), ref_table.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(fk, (Some("crm".into()), "customers".into()));
    }
}
