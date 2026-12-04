//! DDL Viewer tool tab: the exact `CREATE` statement of a schema object,
//! read by introspection (`tabula-introspect` → `tabula-meta`): tables with
//! their indexes, constraints, comments and triggers, views, materialized
//! views, routines, triggers and sequences. Read-only, with Copy and
//! "Open in console".

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use tabula_meta::SchemaObjects;

use crate::connection_manager::Choice;
use crate::metadata::{Metadata, ObjectsState};
use crate::objects::{ObjectKind, ObjectRef, group_objects, object_ddl};
use crate::tools::{ToolContext, ToolEvent};
use crate::workspace::Workspace;

/// Separates the parts of an object key in the object picker.
const SEP: char = '\u{1f}';

/// Open (or focus) a DDL viewer on one object.
pub fn open_object_ddl(
    ws: &mut Workspace,
    target: ObjectRef,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(ctx) = ws.tool_context() else {
        return;
    };
    let key = format!(
        "ddl{SEP}{}{SEP}{}{SEP}{}{SEP}{}{SEP}{}",
        target.database.as_deref().unwrap_or_default(),
        target.schema,
        target.kind.key(),
        target.name,
        target.extra.as_deref().unwrap_or_default()
    );
    let title = format!("DDL: {}", target.name);
    ws.open_tool(key, title, window, cx, move |window, cx| {
        cx.new(|cx| DdlViewerPanel::for_object(ctx, Some(target), window, cx))
    });
}

fn object_key(kind: ObjectKind, name: &str, extra: Option<&str>) -> String {
    format!(
        "{}{SEP}{name}{SEP}{}",
        kind.key(),
        extra.unwrap_or_default()
    )
}

fn parse_key(key: &str) -> Option<(ObjectKind, String, Option<String>)> {
    let mut parts = key.splitn(3, SEP);
    let kind = ObjectKind::from_key(parts.next()?)?;
    let name = parts.next()?.to_owned();
    let extra = parts.next().filter(|e| !e.is_empty()).map(str::to_owned);
    Some((kind, name, extra))
}

pub struct DdlViewerPanel {
    ctx: ToolContext,
    database: Option<String>,
    meta: Entity<Metadata>,
    schema_select: Entity<SelectState<Vec<Choice<String>>>>,
    object_select: Entity<SelectState<Vec<Choice<String>>>>,
    editor: Entity<EditorState>,
    current_sql: String,
    /// Object to show once its schema is introspected.
    wanted: Option<String>,
    /// The objects the picker was filled from.
    shown: Option<Arc<SchemaObjects>>,
    status: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for DdlViewerPanel {}

impl DdlViewerPanel {
    /// A viewer on the default database, starting at its current schema.
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::for_object(ctx, None, window, cx)
    }

    pub fn for_object(
        ctx: ToolContext,
        target: Option<ObjectRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let database = target.as_ref().and_then(|t| t.database.clone());
        let meta = ctx
            .databases
            .update(cx, |d, cx| d.metadata(database.as_deref(), cx));
        let schema_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let object_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        let subscriptions = vec![
            cx.observe_in(&meta, window, |this, _, window, cx| this.sync(window, cx)),
            cx.subscribe_in(
                &schema_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(_)) = event {
                        this.shown = None;
                        this.wanted = None;
                        this.sync(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &object_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(key)) = event {
                        this.wanted = Some(key.clone());
                        this.render_ddl(window, cx);
                    }
                },
            ),
        ];
        let mut this = Self {
            ctx,
            database,
            meta,
            schema_select,
            object_select,
            editor,
            current_sql: String::new(),
            wanted: target
                .as_ref()
                .map(|t| object_key(t.kind, &t.name, t.extra.as_deref())),
            shown: None,
            status: None,
            _subscriptions: subscriptions,
        };
        this.fill_schemas(target.map(|t| t.schema), window, cx);
        this.sync(window, cx);
        this
    }

    fn selected_schema(&self, cx: &App) -> Option<String> {
        self.schema_select.read(cx).selected_value().cloned()
    }

    /// Fill the schema picker (once the schema list is known).
    fn fill_schemas(
        &mut self,
        prefer: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let catalog = self.meta.read(cx).catalog();
        if catalog.schemas.is_empty() {
            return;
        }
        let items: Vec<Choice<String>> = catalog
            .schemas
            .iter()
            .map(|s| Choice::new(s.name.clone(), s.name.clone()))
            .collect();
        let pick = prefer
            .or_else(|| self.selected_schema(cx))
            .or_else(|| catalog.default_schema.clone());
        let ix = pick
            .and_then(|p| items.iter().position(|c| c.value == p))
            .or((!items.is_empty()).then_some(0));
        self.schema_select.update(cx, |s, cx| {
            s.set_items(items, window, cx);
            s.set_selected_index(ix.map(IndexPath::new), window, cx);
        });
    }

    /// Follow the metadata cache: load the schema's objects, refill the
    /// object picker when they (re)load.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.schema_select.read(cx).selected_value().is_none() {
            self.fill_schemas(None, window, cx);
        }
        let Some(schema) = self.selected_schema(cx) else {
            self.status = Some("Loading schemas…".into());
            cx.notify();
            return;
        };
        let state = self.meta.read(cx).objects(&schema).cloned();
        match state {
            None => {
                self.meta.update(cx, |m, cx| m.ensure_objects(&schema, cx));
                self.status = Some(format!("Reading {schema}…"));
            }
            Some(ObjectsState::Loading(_)) => self.status = Some(format!("Reading {schema}…")),
            Some(ObjectsState::Failed(e)) => {
                self.status = None;
                self.set_output(format!("-- Cannot read {schema}: {e}"), window, cx);
            }
            Some(ObjectsState::Ready(objects)) => {
                self.status = None;
                if !self
                    .shown
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &objects))
                {
                    self.fill_objects(objects, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn fill_objects(
        &mut self,
        objects: Arc<SchemaObjects>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let driver = self.ctx.kind();
        // Tables and views straight from introspection.
        let tables: Vec<tabula_sql::TableMeta> = objects
            .tables
            .iter()
            .map(|t| tabula_sql::TableMeta {
                name: t.name.clone(),
                columns: Vec::new(),
                view: false,
            })
            .chain(objects.views.iter().map(|v| tabula_sql::TableMeta {
                name: v.name.clone(),
                columns: Vec::new(),
                view: true,
            }))
            .collect();
        let items: Vec<Choice<String>> = group_objects(driver, &tables, Some(&objects))
            .into_iter()
            .flat_map(|g| {
                g.items.into_iter().map(move |i| {
                    Choice::new(
                        object_key(g.kind, &i.name, i.extra.as_deref()),
                        format!("{}  ·  {}", i.label, g.kind.label()),
                    )
                })
            })
            .collect();
        let wanted = self
            .wanted
            .clone()
            .or_else(|| self.object_select.read(cx).selected_value().cloned());
        let ix = wanted
            .and_then(|w| items.iter().position(|c| c.value == w))
            .or((!items.is_empty()).then_some(0));
        let empty = items.is_empty();
        self.object_select.update(cx, |s, cx| {
            s.set_items(items, window, cx);
            s.set_selected_index(ix.map(IndexPath::new), window, cx);
        });
        self.shown = Some(objects);
        if empty {
            self.set_output("-- This schema has no objects.".into(), window, cx);
        } else {
            self.render_ddl(window, cx);
        }
    }

    fn render_ddl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(objects), Some(schema)) = (self.shown.clone(), self.selected_schema(cx)) else {
            return;
        };
        let Some(key) = self.object_select.read(cx).selected_value().cloned() else {
            return;
        };
        let Some((kind, name, extra)) = parse_key(&key) else {
            return;
        };
        let target = ObjectRef {
            database: self.database.clone(),
            schema,
            kind,
            name,
            extra,
        };
        let text = object_ddl(self.ctx.kind(), &objects, &target).unwrap_or_else(|| {
            format!(
                "-- {} {} was not found. Refresh to read the schema again.",
                kind.label(),
                target.name
            )
        });
        self.set_output(text, window, cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(schema) = self.selected_schema(cx) {
            self.wanted = self.object_select.read(cx).selected_value().cloned();
            crate::objects::refresh_schema(&self.ctx, self.database.as_deref(), &schema, cx);
        }
    }

    fn set_output(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.current_sql = text.clone();
        self.editor
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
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
                    .child(div().text_sm().font_semibold().child("DDL"))
                    .child(
                        div()
                            .w(px(180.))
                            .child(Select::new(&self.schema_select).small()),
                    )
                    .child(
                        div()
                            .w(px(320.))
                            .child(Select::new(&self.object_select).small()),
                    )
                    .child(
                        Button::new("ddl-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Read the schema again")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .children(
                        self.status
                            .clone()
                            .map(|s| div().text_sm().text_color(theme.muted_foreground).child(s)),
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
                            .icon(IconName::SquareTerminal)
                            .label("Open in console")
                            .disabled(!has_sql)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let title = this
                                    .object_select
                                    .read(cx)
                                    .selected_value()
                                    .and_then(|k| parse_key(k))
                                    .map(|(_, name, _)| format!("DDL: {name}"));
                                cx.emit(ToolEvent::OpenInConsole {
                                    title: Some(title.unwrap_or_else(|| "DDL".into())),
                                    sql: this.current_sql.clone(),
                                    run: false,
                                });
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .child(Editor::new(&self.editor).readonly(true).h_full()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ObjectKind, object_key, parse_key};

    #[test]
    fn object_keys_round_trip() {
        let k = object_key(ObjectKind::Routine, "f", Some("f(a int)"));
        assert_eq!(
            parse_key(&k),
            Some((ObjectKind::Routine, "f".into(), Some("f(a int)".into())))
        );
        let k = object_key(ObjectKind::Table, "t", None);
        assert_eq!(parse_key(&k), Some((ObjectKind::Table, "t".into(), None)));
    }
}
