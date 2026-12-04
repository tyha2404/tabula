//! DDL & DML Viewer tool tab: generates `CREATE TABLE` DDL and DML
//! templates (`SELECT`, `INSERT`, `UPDATE`, `DELETE`) from the metadata
//! catalog via `tabula-meta`.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use tabula_meta::{
    Column as MetaColumn, Constraint, ConstraintKind, Table as MetaTable, generate_dml_templates,
    generate_table_ddl,
};
use tabula_sql::TableMeta;

use crate::connection_manager::Choice;
use crate::tools::{ToolContext, ToolEvent};

pub struct DdlViewerPanel {
    ctx: ToolContext,
    schema_select: Entity<SelectState<Vec<Choice<String>>>>,
    table_select: Entity<SelectState<Vec<Choice<String>>>>,
    editor: Entity<EditorState>,
    current_sql: String,
}

impl EventEmitter<ToolEvent> for DdlViewerPanel {}

impl DdlViewerPanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let schema_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let table_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });

        let mut this = Self {
            ctx,
            schema_select: schema_select.clone(),
            table_select: table_select.clone(),
            editor,
            current_sql: String::new(),
        };

        cx.subscribe_in(
            &schema_select,
            window,
            |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                if let SelectEvent::Confirm(Some(schema)) = event {
                    let schema = schema.clone();
                    this.populate_tables(&schema, window, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &table_select,
            window,
            |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                if let SelectEvent::Confirm(Some(table)) = event {
                    let schema = this
                        .schema_select
                        .read(cx)
                        .selected_value()
                        .cloned()
                        .unwrap_or_default();
                    let table = table.clone();
                    this.render_table_ddl(&schema, &table, window, cx);
                }
            },
        )
        .detach();

        this.reload_catalog(window, cx);
        this
    }

    fn reload_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        let catalog = meta.read(cx).catalog();
        let schemas: Vec<Choice<String>> = catalog
            .schemas
            .iter()
            .map(|s| Choice::new(s.name.clone(), s.name.clone()))
            .collect();
        let default_ix = catalog
            .default_schema
            .as_deref()
            .and_then(|def| schemas.iter().position(|c| c.value == def))
            .or_else(|| (!schemas.is_empty()).then_some(0));
        let selected_schema = default_ix.map(|ix| schemas[ix].value.clone());

        self.schema_select.update(cx, |s, cx| {
            s.set_items(schemas, window, cx);
            s.set_selected_index(default_ix.map(IndexPath::new), window, cx);
        });

        if let Some(schema) = selected_schema {
            self.populate_tables(&schema, window, cx);
        } else {
            self.set_output("-- No schemas loaded yet.".into(), window, cx);
        }
    }

    fn populate_tables(&mut self, schema_name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        let catalog = meta.read(cx).catalog();
        let tables: Vec<Choice<String>> = catalog
            .schema(schema_name)
            .and_then(|s| s.tables.as_ref())
            .map(|ts| {
                ts.iter()
                    .filter(|t| !t.view)
                    .map(|t| Choice::new(t.name.clone(), t.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let first = (!tables.is_empty()).then_some(IndexPath::new(0));
        let first_name = tables.first().map(|c| c.value.clone());

        self.table_select.update(cx, |s, cx| {
            s.set_items(tables, window, cx);
            s.set_selected_index(first, window, cx);
        });

        if let Some(table_name) = first_name {
            self.render_table_ddl(schema_name, &table_name, window, cx);
        } else {
            self.set_output(
                format!("-- No tables loaded in schema `{schema_name}`.\n-- Expand it in the Explorer to load metadata."),
                window,
                cx,
            );
        }
    }

    fn render_table_ddl(
        &mut self,
        schema_name: &str,
        table_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        let catalog = meta.read(cx).catalog();
        let found = catalog
            .schema(schema_name)
            .and_then(|s| s.tables.as_ref())
            .and_then(|ts| ts.iter().find(|t| t.name == table_name))
            .cloned();

        let Some(table_meta) = found else {
            self.set_output(
                format!("-- Table `{schema_name}.{table_name}` not found in cache."),
                window,
                cx,
            );
            return;
        };

        let meta_table = to_meta_table(&table_meta);
        let dialect = self.ctx.dialect();
        let schema_opt = (!schema_name.is_empty()).then_some(schema_name);
        let ddl = generate_table_ddl(dialect, schema_opt, &meta_table);
        let dml = generate_dml_templates(dialect, schema_opt, &meta_table);

        let full = format!(
            "-- DDL\n{ddl}\n\n-- DML Templates\n{}\n\n{}\n\n{}\n\n{}\n",
            dml.select, dml.insert, dml.update, dml.delete
        );
        self.set_output(full, window, cx);
    }

    fn set_output(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.current_sql = text.clone();
        self.editor
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
    }
}

fn to_meta_table(t: &TableMeta) -> MetaTable {
    let pk_cols: Vec<String> = t
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| c.name.clone())
        .collect();
    let constraints = if pk_cols.is_empty() {
        Vec::new()
    } else {
        vec![Constraint {
            name: format!("{}_pkey", t.name),
            kind: ConstraintKind::PrimaryKey { columns: pk_cols },
        }]
    };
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
        constraints,
        comment: None,
    }
}

impl Render for DdlViewerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let has_sql = !self.current_sql.trim().is_empty();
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
                    .child(div().text_sm().font_semibold().child("DDL Viewer"))
                    .child(
                        div()
                            .w(px(180.))
                            .child(Select::new(&self.schema_select).small()),
                    )
                    .child(
                        div()
                            .w(px(220.))
                            .child(Select::new(&self.table_select).small()),
                    )
                    .child(
                        Button::new("ddl-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reload_catalog(window, cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("ddl-copy")
                            .small()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .disabled(!has_sql)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    this.current_sql.clone(),
                                ));
                            })),
                    )
                    .child(
                        Button::new("ddl-console")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Open in Console")
                            .disabled(!has_sql)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let title = this
                                    .table_select
                                    .read(cx)
                                    .selected_value()
                                    .map(|t| format!("DDL: {t}"));
                                cx.emit(ToolEvent::OpenInConsole {
                                    title,
                                    sql: this.current_sql.clone(),
                                    run: false,
                                });
                            })),
                    ),
            )
            .child(div().flex_1().p_2().child(Editor::new(&self.editor)))
    }
}
