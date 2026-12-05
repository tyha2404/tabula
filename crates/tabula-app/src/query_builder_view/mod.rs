//! Visual Query Builder tool tab.
//!
//! Pick tables from the schema (joins are suggested from foreign keys and
//! their kind can be changed), fill the design grid (column, alias,
//! aggregate, sort, visible, group), add WHERE / HAVING conditions in AND/OR
//! groups, DISTINCT and LIMIT. The SQL pane follows the builder; editing the
//! SQL and pressing Parse rebuilds the builder (`QueryModel::from_sql`) and
//! lists what it could not represent. Preview runs the query with LIMIT 100
//! on its own session; "Send to console" hands the SQL to a console.

mod design;

use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::{DriverKind, QueryEvent, Value};
use tabula_meta::SchemaObjects;
use tabula_sql::{
    AggregateFn, ConditionNode, Dialect, JoinKind, LogicalOp, QbJoin, QbRawJoin, QbTable,
    QueryModel, SortDir,
};

use self::design::{CondGroup, Design, GridRow, OPERATORS, op_takes_value};
use crate::connection_manager::Choice;
use crate::tools::{ToolContext, ToolEvent};
use crate::workspace::Workspace;

/// Rows fetched by Preview.
const PREVIEW_ROWS: usize = 100;

/// Tools menu entry: open (or focus) the Query Builder.
pub fn open_query_builder(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(ctx) = ws.tool_context() else {
        window.push_notification(Notification::warning("Connect to a database first."), cx);
        return;
    };
    ws.open_tool(
        "query-builder",
        "Query Builder",
        window,
        cx,
        move |window, cx| cx.new(|cx| QueryBuilderPanel::new(ctx, window, cx)),
    );
}

struct RowUi {
    data: GridRow,
    alias: Entity<InputState>,
}

enum CondUi {
    Pred {
        left: Entity<InputState>,
        op: String,
        right: Entity<InputState>,
    },
    Group(GroupUi),
    Raw(Entity<InputState>),
}

struct GroupUi {
    op: LogicalOp,
    items: Vec<CondUi>,
}

impl GroupUi {
    fn new() -> Self {
        Self {
            op: LogicalOp::And,
            items: Vec::new(),
        }
    }

    fn to_group(&self, cx: &App) -> CondGroup {
        CondGroup {
            op: self.op,
            items: self.items.iter().map(|i| i.to_node(cx)).collect(),
        }
    }

    fn at_mut(&mut self, path: &[usize]) -> Option<&mut GroupUi> {
        match path.split_first() {
            None => Some(self),
            Some((&i, rest)) => match self.items.get_mut(i)? {
                CondUi::Group(g) => g.at_mut(rest),
                _ => None,
            },
        }
    }
}

impl CondUi {
    fn to_node(&self, cx: &App) -> ConditionNode {
        match self {
            CondUi::Pred { left, op, right } => ConditionNode::Predicate {
                left: left.read(cx).value().to_string(),
                op: op.clone(),
                right: right.read(cx).value().to_string(),
            },
            CondUi::Group(g) => ConditionNode::Group {
                op: g.op,
                children: g.items.iter().map(|i| i.to_node(cx)).collect(),
            },
            CondUi::Raw(text) => ConditionNode::Raw(text.read(cx).value().to_string()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Where,
    Having,
}

enum Preview {
    None,
    Running,
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        elapsed_ms: u128,
    },
    Failed(String),
}

pub struct QueryBuilderPanel {
    ctx: ToolContext,
    schema_select: Entity<SelectState<Vec<Choice<String>>>>,
    table_filter: Entity<InputState>,
    schema: Option<Arc<SchemaObjects>>,
    tables: Vec<QbTable>,
    joins: Vec<QbJoin>,
    raw_joins: Vec<QbRawJoin>,
    rows: Vec<RowUi>,
    where_: GroupUi,
    having: GroupUi,
    distinct: bool,
    auto_group: bool,
    limit: Entity<InputState>,
    sql: Entity<EditorState>,
    /// Warnings of the last SQL generation or parse.
    warnings: Vec<String>,
    parse_note: Option<String>,
    preview: Preview,
    loading: bool,
    error: Option<String>,
    _load_task: Option<Task<()>>,
    _preview_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    /// Subscriptions of the builder's inputs (replaced on every rebuild).
    input_subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for QueryBuilderPanel {}

impl QueryBuilderPanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let schema_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let table_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables…"));
        let limit = cx.new(|cx| InputState::new(window, cx).placeholder("none"));
        let sql = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(false)
                .soft_wrap(true)
                .language("sql")
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &schema_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(_)) = event {
                        this.load_schema(window, cx);
                    }
                },
            ),
            cx.subscribe_in(&table_filter, window, |_, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&limit, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    this.refresh_sql(window, cx);
                }
            }),
        ];
        let mut this = Self {
            ctx,
            schema_select,
            table_filter,
            schema: None,
            tables: Vec::new(),
            joins: Vec::new(),
            raw_joins: Vec::new(),
            rows: Vec::new(),
            where_: GroupUi::new(),
            having: GroupUi::new(),
            distinct: false,
            auto_group: true,
            limit,
            sql,
            warnings: Vec::new(),
            parse_note: None,
            preview: Preview::None,
            loading: false,
            error: None,
            _load_task: None,
            _preview_task: None,
            _subscriptions: subscriptions,
            input_subscriptions: Vec::new(),
        };
        this.load_schemas(window, cx);
        this.refresh_sql(window, cx);
        this
    }

    fn dialect(&self) -> Dialect {
        self.ctx.dialect()
    }

    // ----- loading -------------------------------------------------------

    fn load_schemas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        let preferred = meta.read(cx).catalog().default_schema.clone();
        let ctx = self.ctx.clone();
        self.loading = true;
        let task = crate::runtime::run(async move {
            let conn = ctx.open(None).await?;
            let schemas = conn.list_schemas().await?;
            let current = match conn.kind() {
                DriverKind::Postgres => {
                    crate::diagram_view::current_value(&*conn, "SELECT current_schema()").await
                }
                DriverKind::MySql => {
                    crate::diagram_view::current_value(&*conn, "SELECT DATABASE()").await
                }
                DriverKind::Sqlite => Some("main".to_string()),
            };
            Ok((schemas, current))
        });
        self._load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((schemas, current)) => {
                        let ix = preferred
                            .or(current)
                            .and_then(|p| schemas.iter().position(|s| *s == p))
                            .or_else(|| schemas.iter().position(|s| s == "public"))
                            .or((!schemas.is_empty()).then_some(0));
                        let items: Vec<Choice<String>> = schemas
                            .into_iter()
                            .map(|s| Choice::new(s.clone(), s))
                            .collect();
                        this.schema_select.update(cx, |s, cx| {
                            s.set_items(items, window, cx);
                            s.set_selected_index(ix.map(IndexPath::new), window, cx);
                        });
                        this.load_schema(window, cx);
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(schema) = self.schema_select.read(cx).selected_value().cloned() else {
            return;
        };
        let ctx = self.ctx.clone();
        self.loading = true;
        self.error = None;
        cx.notify();
        let task = crate::runtime::run(async move {
            let conn = ctx.open(None).await?;
            tabula_introspect::introspect_schema(&*conn, &schema).await
        });
        self._load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(objects) => {
                        let changed = this
                            .schema
                            .as_ref()
                            .is_some_and(|s| s.schema != objects.schema);
                        this.schema = Some(Arc::new(objects));
                        if changed {
                            this.apply_design(Design::default(), window, cx);
                        }
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    // ----- design <-> UI -------------------------------------------------

    fn design(&self, cx: &App) -> Design {
        let limit = self.limit.read(cx).value().trim().parse::<usize>().ok();
        Design {
            distinct: self.distinct,
            limit,
            tables: self.tables.clone(),
            joins: self.joins.clone(),
            raw_joins: self.raw_joins.clone(),
            rows: self
                .rows
                .iter()
                .map(|r| GridRow {
                    alias: r.alias.read(cx).value().to_string(),
                    ..r.data.clone()
                })
                .collect(),
            where_: self.where_.to_group(cx),
            having: self.having.to_group(cx),
            auto_group: self.auto_group,
        }
    }

    /// A text field that regenerates the SQL as it changes.
    fn field(
        &mut self,
        value: &str,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let value = value.to_string();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(value)
        });
        self.input_subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, e: &InputEvent, window, cx| {
                if let InputEvent::Change = e {
                    this.refresh_sql(window, cx);
                }
            },
        ));
        input
    }

    fn cond_ui(
        &mut self,
        node: &ConditionNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CondUi {
        match node {
            ConditionNode::Predicate { left, op, right } => CondUi::Pred {
                left: self.field(left, "column or expression", window, cx),
                op: op.clone(),
                right: self.field(right, "value", window, cx),
            },
            ConditionNode::Group { op, children } => CondUi::Group(GroupUi {
                op: *op,
                items: children
                    .iter()
                    .map(|c| self.cond_ui(c, window, cx))
                    .collect(),
            }),
            ConditionNode::Raw(sql) => CondUi::Raw(self.field(sql, "SQL condition", window, cx)),
        }
    }

    fn group_ui(&mut self, g: &CondGroup, window: &mut Window, cx: &mut Context<Self>) -> GroupUi {
        GroupUi {
            op: g.op,
            items: g
                .items
                .iter()
                .map(|c| self.cond_ui(c, window, cx))
                .collect(),
        }
    }

    /// Replace the whole builder with `d`.
    fn apply_design(&mut self, d: Design, window: &mut Window, cx: &mut Context<Self>) {
        self.input_subscriptions.clear();
        self.distinct = d.distinct;
        self.auto_group = d.auto_group;
        self.tables = d.tables;
        self.joins = d.joins;
        self.raw_joins = d.raw_joins;
        let limit = d.limit.map(|l| l.to_string()).unwrap_or_default();
        self.limit
            .update(cx, |i, cx| i.set_value(limit, window, cx));
        self.rows = d
            .rows
            .into_iter()
            .map(|r| RowUi {
                alias: self.field(&r.alias, "alias", window, cx),
                data: r,
            })
            .collect();
        self.where_ = self.group_ui(&d.where_, window, cx);
        self.having = self.group_ui(&d.having, window, cx);
        self.refresh_sql(window, cx);
    }

    /// Regenerate the SQL pane from the builder.
    fn refresh_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.design(cx).to_model();
        let (sql, warnings) = model.to_sql_with_warnings(self.dialect());
        let sql = if model.tables.is_empty() && model.columns.is_empty() {
            String::new()
        } else {
            sql
        };
        self.warnings = warnings;
        self.parse_note = None;
        self.sql.update(cx, |e, cx| {
            if e.value() != sql {
                e.set_value(sql, window, cx);
            }
        });
        cx.notify();
    }

    /// Rebuild the builder from the SQL pane.
    fn parse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.sql.read(cx).value().to_string();
        let (model, warnings) = QueryModel::from_sql(&text, self.dialect());
        let design = Design::from_model(&model);
        let keep_text = !warnings.is_empty();
        self.apply_design(design, window, cx);
        if keep_text {
            // Keep what the user wrote; the builder shows what it understood.
            self.sql.update(cx, |e, cx| e.set_value(text, window, cx));
            self.parse_note = Some(format!(
                "Parsed with {} warning(s); the SQL below is what you wrote, the builder shows what it could represent.",
                warnings.len()
            ));
        } else {
            self.parse_note = Some("Parsed: the builder now matches the SQL.".into());
        }
        // What the SQL could not say, then what the builder cannot generate.
        let generated = std::mem::take(&mut self.warnings);
        self.warnings = warnings;
        self.warnings.extend(generated);
        cx.notify();
    }

    // ----- builder edits -------------------------------------------------

    fn add_table(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(schema) = self.schema.clone() else {
            return;
        };
        let mut d = self.design(cx);
        d.add_table(&schema, name);
        self.tables = d.tables;
        self.joins = d.joins;
        self.refresh_sql(window, cx);
    }

    fn remove_table(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut d = self.design(cx);
        d.remove_table(index);
        self.apply_design(d, window, cx);
    }

    fn add_row(&mut self, column: String, window: &mut Window, cx: &mut Context<Self>) {
        let alias = self.field("", "alias", window, cx);
        self.rows.push(RowUi {
            data: GridRow::new(column),
            alias,
        });
        self.refresh_sql(window, cx);
    }

    fn edit_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut GridRow),
    ) {
        if let Some(r) = self.rows.get_mut(index) {
            f(&mut r.data);
        }
        self.refresh_sql(window, cx);
    }

    fn group_mut(&mut self, which: Which, path: &[usize]) -> Option<&mut GroupUi> {
        match which {
            Which::Where => self.where_.at_mut(path),
            Which::Having => self.having.at_mut(path),
        }
    }

    fn add_condition(
        &mut self,
        which: Which,
        path: Vec<usize>,
        kind: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let item = match kind {
            "group" => CondUi::Group(GroupUi {
                op: LogicalOp::Or,
                items: vec![self.cond_ui(&blank_predicate(), window, cx)],
            }),
            "raw" => CondUi::Raw(self.field("", "SQL condition", window, cx)),
            _ => self.cond_ui(&blank_predicate(), window, cx),
        };
        if let Some(g) = self.group_mut(which, &path) {
            g.items.push(item);
        }
        self.refresh_sql(window, cx);
    }

    /// Remove the item at `path` (its last index inside the parent group).
    fn remove_condition(
        &mut self,
        which: Which,
        path: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((&last, parent)) = path.split_last()
            && let Some(g) = self.group_mut(which, parent)
            && last < g.items.len()
        {
            g.items.remove(last);
        }
        self.refresh_sql(window, cx);
    }

    fn toggle_group_op(
        &mut self,
        which: Which,
        path: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(g) = self.group_mut(which, &path) {
            g.op = match g.op {
                LogicalOp::And => LogicalOp::Or,
                LogicalOp::Or => LogicalOp::And,
            };
        }
        self.refresh_sql(window, cx);
    }

    fn set_condition_op(
        &mut self,
        which: Which,
        path: Vec<usize>,
        op: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((&last, parent)) = path.split_last()
            && let Some(g) = self.group_mut(which, parent)
            && let Some(CondUi::Pred { op: current, .. }) = g.items.get_mut(last)
        {
            *current = op.to_string();
        }
        self.refresh_sql(window, cx);
    }

    fn set_condition_left(
        &mut self,
        which: Which,
        path: Vec<usize>,
        column: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut target = None;
        if let Some((&last, parent)) = path.split_last()
            && let Some(g) = self.group_mut(which, parent)
            && let Some(CondUi::Pred { left, .. }) = g.items.get(last)
        {
            target = Some(left.clone());
        }
        if let Some(left) = target {
            left.update(cx, |i, cx| i.set_value(column, window, cx));
        }
        self.refresh_sql(window, cx);
    }

    // ----- actions -------------------------------------------------------

    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut model = self.design(cx).to_model();
        if model.tables.is_empty() {
            self.preview = Preview::Failed("Add a table first.".into());
            cx.notify();
            return;
        }
        model.limit = Some(model.limit.map_or(PREVIEW_ROWS, |l| l.min(PREVIEW_ROWS)));
        let sql = model.to_sql(self.dialect());
        let ctx = self.ctx.clone();
        self.preview = Preview::Running;
        cx.notify();
        let started = Instant::now();
        let task = crate::runtime::run(async move {
            let conn = ctx.open(None).await?;
            let mut stream = conn.execute(&sql, PREVIEW_ROWS).await?;
            let mut columns = Vec::new();
            let mut rows: Vec<Vec<String>> = Vec::new();
            while let Some(ev) = stream.next().await {
                match ev? {
                    QueryEvent::Columns(c) => columns = c.into_iter().map(|c| c.name).collect(),
                    QueryEvent::Rows(batch) => {
                        for row in batch {
                            if rows.len() < PREVIEW_ROWS {
                                rows.push(row.iter().map(cell_text).collect());
                            }
                        }
                    }
                    QueryEvent::Done { .. } => {}
                }
            }
            Ok((columns, rows))
        });
        self._preview_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.preview = match result {
                    Ok((columns, rows)) => Preview::Rows {
                        columns,
                        rows,
                        elapsed_ms: started.elapsed().as_millis(),
                    },
                    Err(e) => Preview::Failed(e.to_string()),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn send_to_console(&mut self, cx: &mut Context<Self>) {
        let sql = self.sql.read(cx).value().trim().to_string();
        if !sql.is_empty() {
            cx.emit(ToolEvent::OpenInConsole {
                title: Some("Query Builder".into()),
                sql,
                run: false,
            });
        }
    }

    /// `q.column` for every column of the tables in the builder.
    fn column_choices(&self) -> Vec<String> {
        let Some(schema) = &self.schema else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in &self.tables {
            let q = t.qualifier();
            if let Some(meta) = schema.tables.iter().find(|m| m.name == t.name) {
                out.extend(meta.columns.iter().map(|c| format!("{q}.{}", c.name)));
            }
        }
        out
    }
}

fn blank_predicate() -> ConditionNode {
    ConditionNode::Predicate {
        left: String::new(),
        op: "=".into(),
        right: String::new(),
    }
}

fn cell_text(v: &Value) -> String {
    let s = v.display();
    if s.chars().count() > 80 {
        let mut t: String = s.chars().take(80).collect();
        t.push('…');
        t
    } else {
        s.into_owned()
    }
}

fn id(s: String) -> ElementId {
    ElementId::Name(s.into())
}

fn agg_label(a: Option<AggregateFn>) -> &'static str {
    a.map_or("—", AggregateFn::as_sql)
}

fn sort_label(s: Option<SortDir>) -> &'static str {
    match s {
        None => "—",
        Some(SortDir::Asc) => "ASC",
        Some(SortDir::Desc) => "DESC",
    }
}

fn kind_label(k: JoinKind) -> &'static str {
    match k {
        JoinKind::Inner => "INNER",
        JoinKind::Left => "LEFT",
        JoinKind::Right => "RIGHT",
        JoinKind::Full => "FULL",
    }
}

// ----- rendering -----------------------------------------------------------

impl QueryBuilderPanel {
    fn section_title(&self, title: &'static str, cx: &App) -> Div {
        div()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(title)
    }

    fn render_table_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let filter = self.table_filter.read(cx).value().to_lowercase();
        let names: Vec<String> = self
            .schema
            .as_ref()
            .map(|s| {
                s.tables
                    .iter()
                    .map(|t| t.name.clone())
                    .filter(|n| filter.is_empty() || n.to_lowercase().contains(&filter))
                    .collect()
            })
            .unwrap_or_default();
        v_flex()
            .w(px(210.))
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .child(self.section_title("TABLES — click to add", cx))
                    .child(Input::new(&self.table_filter).small()),
            )
            .child(
                div()
                    .id("qb-table-list")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .children(names.into_iter().enumerate().map(|(i, name)| {
                        let added = self.tables.iter().any(|t| t.name == name);
                        let n = name.clone();
                        h_flex()
                            .id(("qb-table", i))
                            .px_2()
                            .py_1()
                            .gap_1()
                            .text_xs()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .child(div().w(px(12.)).text_color(theme.primary).child(if added {
                                "✓"
                            } else {
                                "+"
                            }))
                            .child(div().truncate().child(name))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_table(&n, window, cx)
                            }))
                    })),
            )
    }

    fn render_tables_and_joins(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let weak = cx.entity().downgrade();
        v_flex()
            .gap_1()
            .child(self.section_title("FROM / JOINS", cx))
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .when(self.tables.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("No tables yet — click a table on the left."),
                        )
                    })
                    .children(self.tables.iter().enumerate().map(|(i, t)| {
                        let label = match &t.alias {
                            Some(a) => format!("{} {a}", t.name),
                            None => t.name.clone(),
                        };
                        h_flex()
                            .gap_1()
                            .pl_2()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .child(label)
                            .child(
                                Button::new(("qb-rm-table", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Remove table")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.remove_table(i, window, cx)
                                    })),
                            )
                    })),
            )
            .children(self.joins.iter().enumerate().map(|(i, j)| {
                let w = weak.clone();
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(
                        crate::pick::menu_button(
                            ("qb-join-kind", i),
                            format!("{} JOIN", kind_label(j.kind)),
                        )
                        .dropdown_menu(move |mut menu, _, _| {
                            for kind in [
                                JoinKind::Inner,
                                JoinKind::Left,
                                JoinKind::Right,
                                JoinKind::Full,
                            ] {
                                let w = w.clone();
                                menu = menu.item(PopupMenuItem::new(kind.as_sql()).on_click(
                                    move |_, window, cx| {
                                        w.update(cx, |this, cx| {
                                            if let Some(j) = this.joins.get_mut(i) {
                                                j.kind = kind;
                                            }
                                            this.refresh_sql(window, cx);
                                        })
                                        .ok();
                                    },
                                ));
                            }
                            menu
                        }),
                    )
                    .child(div().font_family("monospace").child(format!(
                        "{}.{} = {}.{}",
                        j.left_table, j.left_column, j.right_table, j.right_column
                    )))
                    .child(
                        Button::new(("qb-rm-join", i))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Remove join (the table becomes a CROSS JOIN)")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if i < this.joins.len() {
                                    this.joins.remove(i);
                                }
                                this.refresh_sql(window, cx);
                            })),
                    )
            }))
            .children(self.raw_joins.iter().enumerate().map(|(i, j)| {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(div().child(format!("{} JOIN {} ON", kind_label(j.kind), j.table)))
                    .child(div().font_family("monospace").child(j.on.clone()))
                    .child(
                        Button::new(("qb-rm-raw-join", i))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if i < this.raw_joins.len() {
                                    this.raw_joins.remove(i);
                                }
                                this.refresh_sql(window, cx);
                            })),
                    )
            }))
    }

    fn render_grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let weak = cx.entity().downgrade();
        let choices = self.column_choices();
        let design = self.design(cx);
        let header = |t: &'static str, w: f32| div().w(px(w)).child(t);
        let mut add_choices = vec!["*".to_string()];
        add_choices.extend(self.tables.iter().map(|t| format!("{}.*", t.qualifier())));
        add_choices.extend(choices.iter().cloned());
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(self.section_title("COLUMNS", cx))
                    .child(div().flex_1())
                    .child(
                        Checkbox::new("qb-auto-group")
                            .small()
                            .label("Group automatically when aggregating")
                            .checked(self.auto_group)
                            .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                this.auto_group = *checked;
                                this.refresh_sql(window, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(header("Column", 190.))
                    .child(header("Alias", 110.))
                    .child(header("Aggregate", 80.))
                    .child(header("Sort", 64.))
                    .child(header("Show", 44.))
                    .child(header("Group", 44.)),
            )
            .children(self.rows.iter().enumerate().map(|(i, r)| {
                let grouped = design.grouped(&design.rows[i]);
                let (w1, w2, w3) = (weak.clone(), weak.clone(), weak.clone());
                let choices = choices.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div().w(px(190.)).child(
                            crate::pick::menu_button(("qb-col", i), r.data.column.clone())
                                .w_full()
                                .dropdown_menu(move |mut menu, _, _| {
                                    menu = menu.scrollable(true).max_h(px(360.));
                                    let mut all = vec!["*".to_string()];
                                    all.extend(choices.iter().cloned());
                                    for c in all {
                                        let w = w1.clone();
                                        let value = c.clone();
                                        menu = menu.item(PopupMenuItem::new(c).on_click(
                                            move |_, window, cx| {
                                                let value = value.clone();
                                                w.update(cx, |this, cx| {
                                                    this.edit_row(i, window, cx, |r| {
                                                        r.column = value
                                                    })
                                                })
                                                .ok();
                                            },
                                        ));
                                    }
                                    menu
                                }),
                        ),
                    )
                    .child(div().w(px(110.)).child(Input::new(&r.alias).small()))
                    .child(
                        div().w(px(80.)).child(
                            crate::pick::menu_button(("qb-agg", i), agg_label(r.data.aggregate))
                                .w_full()
                                .dropdown_menu(move |mut menu, _, _| {
                                    let options = [
                                        None,
                                        Some(AggregateFn::Count),
                                        Some(AggregateFn::Sum),
                                        Some(AggregateFn::Avg),
                                        Some(AggregateFn::Min),
                                        Some(AggregateFn::Max),
                                    ];
                                    for a in options {
                                        let w = w2.clone();
                                        menu =
                                            menu.item(PopupMenuItem::new(agg_label(a)).on_click(
                                                move |_, window, cx| {
                                                    w.update(cx, |this, cx| {
                                                        this.edit_row(i, window, cx, |r| {
                                                            r.aggregate = a
                                                        })
                                                    })
                                                    .ok();
                                                },
                                            ));
                                    }
                                    menu
                                }),
                        ),
                    )
                    .child(
                        div().w(px(64.)).child(
                            crate::pick::menu_button(("qb-sort", i), sort_label(r.data.sort))
                                .w_full()
                                .dropdown_menu(move |mut menu, _, _| {
                                    for s in [None, Some(SortDir::Asc), Some(SortDir::Desc)] {
                                        let w = w3.clone();
                                        menu =
                                            menu.item(PopupMenuItem::new(sort_label(s)).on_click(
                                                move |_, window, cx| {
                                                    w.update(cx, |this, cx| {
                                                        this.edit_row(i, window, cx, |r| r.sort = s)
                                                    })
                                                    .ok();
                                                },
                                            ));
                                    }
                                    menu
                                }),
                        ),
                    )
                    .child(
                        div().w(px(44.)).child(
                            Checkbox::new(("qb-visible", i))
                                .small()
                                .checked(r.data.visible)
                                .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                                    let v = *checked;
                                    this.edit_row(i, window, cx, |r| r.visible = v)
                                })),
                        ),
                    )
                    .child(
                        div().w(px(44.)).child(
                            Checkbox::new(("qb-group", i))
                                .small()
                                .checked(grouped)
                                .disabled(self.auto_group)
                                .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                                    let v = *checked;
                                    this.edit_row(i, window, cx, |r| r.group_by = v)
                                })),
                        ),
                    )
                    .child(
                        Button::new(("qb-rm-col", i))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Remove column")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if i < this.rows.len() {
                                    this.rows.remove(i);
                                }
                                this.refresh_sql(window, cx);
                            })),
                    )
            }))
            .child(
                h_flex().child(
                    Button::new("qb-add-col")
                        .small()
                        .icon(IconName::Plus)
                        .label("Add column")
                        .disabled(self.tables.is_empty())
                        .dropdown_caret(true)
                        .dropdown_menu(move |mut menu, _, _| {
                            menu = menu.scrollable(true).max_h(px(360.));
                            for c in add_choices.clone() {
                                let w = weak.clone();
                                let value = c.clone();
                                menu = menu.item(PopupMenuItem::new(c).on_click(
                                    move |_, window, cx| {
                                        let value = value.clone();
                                        w.update(cx, |this, cx| this.add_row(value, window, cx))
                                            .ok();
                                    },
                                ));
                            }
                            menu
                        }),
                ),
            )
    }

    fn render_group(
        &self,
        which: Which,
        group: &GroupUi,
        path: Vec<usize>,
        choices: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let weak = cx.entity().downgrade();
        let key = format!("{which:?}-{path:?}");
        let op_label = match group.op {
            LogicalOp::And => "AND",
            LogicalOp::Or => "OR",
        };
        let mut items: Vec<AnyElement> = Vec::new();
        for (i, item) in group.items.iter().enumerate() {
            let mut p = path.clone();
            p.push(i);
            let ikey = format!("{which:?}-{p:?}");
            let remove = {
                let p = p.clone();
                Button::new(id(format!("qb-rm-cond-{ikey}")))
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.remove_condition(which, p.clone(), window, cx)
                    }))
            };
            let el = match item {
                CondUi::Pred { left, op, right } => {
                    let (wl, wo) = (weak.clone(), weak.clone());
                    let (pl, po) = (p.clone(), p.clone());
                    let choices = choices.to_vec();
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            div().w(px(200.)).child(
                                Input::new(left).small().suffix(
                                    Button::new(id(format!("qb-cond-col-{ikey}")))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::ChevronDown)
                                        .tooltip("Pick a column")
                                        .dropdown_menu(move |mut menu, _, _| {
                                            menu = menu.scrollable(true).max_h(px(360.));
                                            for c in choices.clone() {
                                                let (w, p, value) =
                                                    (wl.clone(), pl.clone(), c.clone());
                                                menu = menu.item(PopupMenuItem::new(c).on_click(
                                                    move |_, window, cx| {
                                                        let (p, value) = (p.clone(), value.clone());
                                                        w.update(cx, |this, cx| {
                                                            this.set_condition_left(
                                                                which, p, value, window, cx,
                                                            )
                                                        })
                                                        .ok();
                                                    },
                                                ));
                                            }
                                            menu
                                        }),
                                ),
                            ),
                        )
                        .child(
                            div().w(px(96.)).child(
                                crate::pick::menu_button(
                                    id(format!("qb-cond-op-{ikey}")),
                                    op.clone(),
                                )
                                .w_full()
                                .dropdown_menu(
                                    move |mut menu, _, _| {
                                        for o in OPERATORS {
                                            let (w, p) = (wo.clone(), po.clone());
                                            menu = menu.item(PopupMenuItem::new(*o).on_click(
                                                move |_, window, cx| {
                                                    let p = p.clone();
                                                    w.update(cx, |this, cx| {
                                                        this.set_condition_op(
                                                            which, p, o, window, cx,
                                                        )
                                                    })
                                                    .ok();
                                                },
                                            ));
                                        }
                                        menu
                                    },
                                ),
                            ),
                        )
                        .when(op_takes_value(op), |el| {
                            el.child(div().w(px(170.)).child(Input::new(right).small()))
                        })
                        .child(remove)
                        .into_any_element()
                }
                CondUi::Raw(text) => h_flex()
                    .gap_1()
                    .child(div().w(px(470.)).child(Input::new(text).small()))
                    .child(remove)
                    .into_any_element(),
                CondUi::Group(g) => h_flex()
                    .items_start()
                    .gap_1()
                    .child(
                        div()
                            .pl_2()
                            .border_l_2()
                            .border_color(theme.primary.opacity(0.5))
                            .child(self.render_group(which, g, p.clone(), choices, cx)),
                    )
                    .child(remove)
                    .into_any_element(),
            };
            items.push(el);
        }
        let (pa, pb, pc, pd) = (path.clone(), path.clone(), path.clone(), path);
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new(id(format!("qb-op-{key}")))
                            .small()
                            .label(format!(
                                "Match {}",
                                if op_label == "AND" {
                                    "ALL (AND)"
                                } else {
                                    "ANY (OR)"
                                }
                            ))
                            .tooltip("Toggle AND / OR")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_group_op(which, pa.clone(), window, cx)
                            })),
                    )
                    .child(
                        Button::new(id(format!("qb-add-cond-{key}")))
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label("Condition")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_condition(which, pb.clone(), "pred", window, cx)
                            })),
                    )
                    .child(
                        Button::new(id(format!("qb-add-group-{key}")))
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label("Group")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_condition(which, pc.clone(), "group", window, cx)
                            })),
                    )
                    .child(
                        Button::new(id(format!("qb-add-raw-{key}")))
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label("SQL")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_condition(which, pd.clone(), "raw", window, cx)
                            })),
                    ),
            )
            .children(items)
            .into_any_element()
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        match &self.preview {
            Preview::None => div()
                .p_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Press Preview to run the query (first 100 rows).")
                .into_any_element(),
            Preview::Running => div().p_2().text_xs().child("Running…").into_any_element(),
            Preview::Failed(e) => div()
                .p_2()
                .text_xs()
                .text_color(theme.danger)
                .child(e.clone())
                .into_any_element(),
            Preview::Rows {
                columns,
                rows,
                elapsed_ms,
            } => {
                let cell_w = px(130.);
                let width = cell_w * columns.len().max(1) as f32;
                v_flex()
                    .size_full()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} rows · {elapsed_ms} ms", rows.len())),
                    )
                    .child(
                        div()
                            .id("qb-preview")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_scroll()
                            .child(
                                v_flex()
                                    .w(width)
                                    .text_xs()
                                    .child(
                                        h_flex()
                                            .bg(theme.title_bar)
                                            .border_b_1()
                                            .border_color(theme.border)
                                            .font_semibold()
                                            .children(columns.iter().map(|c| {
                                                div()
                                                    .w(cell_w)
                                                    .px_1()
                                                    .py_0p5()
                                                    .truncate()
                                                    .child(c.clone())
                                            })),
                                    )
                                    .children(rows.iter().map(|r| {
                                        h_flex().border_b_1().border_color(theme.border).children(
                                            r.iter().map(|v| {
                                                div()
                                                    .w(cell_w)
                                                    .px_1()
                                                    .py_0p5()
                                                    .truncate()
                                                    .child(v.clone())
                                            }),
                                        )
                                    })),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for QueryBuilderPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let choices = self.column_choices();
        let where_el = self.render_group(Which::Where, &self.where_, Vec::new(), &choices, cx);
        // HAVING offers the aggregates of the grid as left sides too.
        let mut having_choices: Vec<String> = self
            .design(cx)
            .rows
            .iter()
            .filter_map(|r| r.aggregate.map(|a| format!("{}({})", a.as_sql(), r.column)))
            .collect();
        having_choices.extend(choices.iter().cloned());
        let having_el =
            self.render_group(Which::Having, &self.having, Vec::new(), &having_choices, cx);
        let has_tables = !self.tables.is_empty();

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
                    .child(div().text_sm().font_semibold().child("Query Builder"))
                    .child(
                        div()
                            .w(px(170.))
                            .child(Select::new(&self.schema_select).small()),
                    )
                    .child(
                        Button::new("qb-reload")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Re-read the schema")
                            .disabled(self.loading)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load_schema(window, cx)),
                            ),
                    )
                    .child(
                        Checkbox::new("qb-distinct")
                            .small()
                            .label("DISTINCT")
                            .checked(self.distinct)
                            .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                this.distinct = *checked;
                                this.refresh_sql(window, cx);
                            })),
                    )
                    .child(div().text_xs().child("LIMIT"))
                    .child(crate::pick::field(
                        "qb-limit-pick",
                        &self.limit,
                        70.,
                        "Pick a row limit",
                        crate::pick::fixed(crate::pick::LIMITS),
                    ))
                    .child(
                        Button::new("qb-clear")
                            .small()
                            .ghost()
                            .label("Clear")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_design(Design::default(), window, cx);
                                this.preview = Preview::None;
                            })),
                    )
                    .when(self.loading, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Loading…"),
                        )
                    })
                    .when_some(self.error.clone(), |el, e| {
                        el.child(div().text_xs().text_color(theme.danger).truncate().child(e))
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("qb-preview-btn")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Preview")
                            .disabled(!has_tables || matches!(self.preview, Preview::Running))
                            .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                    )
                    .child(
                        Button::new("qb-to-console")
                            .small()
                            .label("Send to console")
                            .on_click(cx.listener(|this, _, _, cx| this.send_to_console(cx))),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h(px(0.))
                    .child(self.render_table_list(cx))
                    .child(
                        div()
                            .id("qb-builder")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .p_3()
                                    .gap_3()
                                    .child(self.render_tables_and_joins(cx))
                                    .child(self.render_grid(cx))
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(self.section_title("WHERE", cx))
                                            .child(where_el),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(self.section_title("HAVING", cx))
                                            .child(having_el),
                                    ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .h(px(260.))
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .w(relative(0.5))
                            .h_full()
                            .p_2()
                            .gap_1()
                            .border_r_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(self.section_title("SQL (editable)", cx))
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("qb-parse")
                                            .small()
                                            .label("Parse")
                                            .tooltip("Rebuild the builder from this SQL")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.parse(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .border_1()
                                    .border_color(theme.border)
                                    .rounded_md()
                                    .child(Editor::new(&self.sql).bordered(false).h_full()),
                            )
                            .when_some(self.parse_note.clone(), |el, n| {
                                el.child(
                                    div().text_xs().text_color(theme.muted_foreground).child(n),
                                )
                            })
                            .children(self.warnings.iter().map(|w| {
                                div()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .child(format!("⚠ {w}"))
                            })),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .child(div().px_2().pt_2().child(self.section_title("PREVIEW", cx)))
                            .child(div().flex_1().min_h(px(0.)).child(self.render_preview(cx))),
                    ),
            )
    }
}
