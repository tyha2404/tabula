//! ER Diagram tool tab: reverse-engineers an entity-relationship diagram
//! from the active schema's metadata catalog via `tabula-diagram`.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use tabula_diagram::{Diagram, from_schema};
use tabula_meta::{
    Column as MetaColumn, Constraint, ConstraintKind, SchemaObjects, Table as MetaTable,
};
use tabula_sql::TableMeta;

use crate::connection_manager::Choice;
use crate::tools::{ToolContext, ToolEvent};

pub struct DiagramPanel {
    ctx: ToolContext,
    schema_select: Entity<SelectState<Vec<Choice<String>>>>,
    diagram: Diagram,
}

impl EventEmitter<ToolEvent> for DiagramPanel {}

impl DiagramPanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let schema_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let mut this = Self {
            ctx,
            schema_select: schema_select.clone(),
            diagram: Diagram::default(),
        };

        cx.subscribe_in(
            &schema_select,
            window,
            |this, _, event: &SelectEvent<Vec<Choice<String>>>, _, cx| {
                if let SelectEvent::Confirm(Some(schema)) = event {
                    let schema = schema.clone();
                    this.build_diagram(&schema, cx);
                }
            },
        )
        .detach();

        this.reload(window, cx);
        this
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let selected = default_ix.map(|ix| schemas[ix].value.clone());

        self.schema_select.update(cx, |s, cx| {
            s.set_items(schemas, window, cx);
            s.set_selected_index(default_ix.map(IndexPath::new), window, cx);
        });

        if let Some(schema) = selected {
            self.build_diagram(&schema, cx);
        } else {
            self.diagram = Diagram::default();
            cx.notify();
        }
    }

    fn build_diagram(&mut self, schema_name: &str, cx: &mut Context<Self>) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        let catalog = meta.read(cx).catalog();
        let tables: Vec<MetaTable> = catalog
            .schema(schema_name)
            .and_then(|s| s.tables.as_ref())
            .map(|ts| ts.iter().filter(|t| !t.view).map(to_meta_table).collect())
            .unwrap_or_default();

        let objects = SchemaObjects {
            schema: schema_name.to_owned(),
            tables,
            ..SchemaObjects::default()
        };
        self.diagram = from_schema(&objects);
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

impl Render for DiagramPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let node_count = self.diagram.nodes.len();
        let edge_count = self.diagram.edges.len();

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
                    .child(div().text_sm().font_semibold().child("ER Diagram"))
                    .child(
                        div()
                            .w(px(200.))
                            .child(Select::new(&self.schema_select).small()),
                    )
                    .child(
                        Button::new("er-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reload(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{node_count} tables · {edge_count} relations")),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("er-copy-json")
                            .small()
                            .icon(IconName::Copy)
                            .label("Copy JSON")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Ok(json) = serde_json::to_string_pretty(&this.diagram) {
                                    cx.write_to_clipboard(ClipboardItem::new_string(json));
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .id("er-canvas")
                    .flex_1()
                    .overflow_scroll()
                    .p_4()
                    .when(self.diagram.nodes.is_empty(), |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("No tables loaded in this schema yet. Expand it in the Explorer and press Refresh."),
                        )
                    })
                    .when(!self.diagram.nodes.is_empty(), |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_4()
                                .children(self.diagram.nodes.iter().map(|node| {
                                    v_flex()
                                        .w(px(260.))
                                        .rounded_md()
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.title_bar)
                                        .child(
                                            h_flex()
                                                .px_3()
                                                .py_1p5()
                                                .border_b_1()
                                                .border_color(theme.border)
                                                .gap_2()
                                                .child(div().text_sm().font_semibold().child(node.table.clone())),
                                        )
                                        .child(
                                            v_flex().py_1().children(node.columns.iter().map(|col| {
                                                let badge = if col.primary_key {
                                                    "PK"
                                                } else if col.foreign_key {
                                                    "FK"
                                                } else {
                                                    ""
                                                };
                                                h_flex()
                                                    .px_3()
                                                    .py_0p5()
                                                    .gap_2()
                                                    .text_xs()
                                                    .child(
                                                        div()
                                                            .w(px(22.))
                                                            .font_semibold()
                                                            .text_color(if col.primary_key {
                                                                theme.warning
                                                            } else {
                                                                theme.primary
                                                            })
                                                            .child(badge),
                                                    )
                                                    .child(div().flex_1().truncate().child(col.name.clone()))
                                                    .child(
                                                        div()
                                                            .text_color(theme.muted_foreground)
                                                            .child(if col.nullable {
                                                                format!("{}?", col.type_name)
                                                            } else {
                                                                col.type_name.clone()
                                                            }),
                                                    )
                                            })),
                                        )
                                })),
                        )
                    }),
            )
    }
}
