//! Schema Compare tool tab: introspect two schemas (or snapshots), show the
//! differences per object (tables, views, materialized views, sequences,
//! functions / procedures, triggers), and generate / apply a migration script.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_compare::{ObjectKind, SchemaDiff, compare_schemas, object_ddl, requalify};
use tabula_meta::{SchemaObjects, quote_ident};
use tabula_sql::Dialect;

use super::endpoint::{Endpoint, EndpointPicker, Resolved, notify, save_text};
use super::logic::{DiffItem, ItemKind, changed_lines, diff_items, migration_script};
use crate::runtime;
use crate::tools::{ToolContext, ToolEvent};

/// One side, loaded.
struct Side {
    objects: SchemaObjects,
    /// The live connection it came from (`None`: a snapshot).
    endpoint: Option<(Endpoint, Option<String>)>,
    label: String,
}

struct Comparison {
    source: Side,
    target: Side,
    dialect: Dialect,
    target_schema: String,
    diff: SchemaDiff,
    items: Vec<DiffItem>,
    checked: Vec<bool>,
}

enum Status {
    Idle,
    Busy(String),
    Info(String),
    Error(String),
}

pub struct SchemaComparePanel {
    source: EndpointPicker,
    target: EndpointPicker,
    /// Optional output path for Save script / Save snapshot (otherwise a
    /// native save dialog is used).
    file: Entity<InputState>,
    script: Entity<EditorState>,
    comparison: Option<Comparison>,
    selected: Option<usize>,
    status: Status,
    _task: Option<Task<()>>,
}

impl EventEmitter<ToolEvent> for SchemaComparePanel {}

impl SchemaComparePanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = EndpointPicker::new("sc-src", ctx.clone(), false, true, window, cx);
        let target = EndpointPicker::new("sc-tgt", ctx, false, true, window, cx);
        for picker in [&source, &target] {
            cx.observe(&picker.select, |_, _, cx| cx.notify()).detach();
        }
        let file = cx.new(|cx| {
            InputState::new(window, cx).placeholder("File (optional: else a save dialog)")
        });
        let script = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        Self {
            source,
            target,
            file,
            script,
            comparison: None,
            selected: None,
            status: Status::Idle,
            _task: None,
        }
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (src, tgt) = match (self.source.resolve(cx), self.target.resolve(cx)) {
            (Ok(s), Ok(t)) => (s, t),
            (Err(e), _) | (_, Err(e)) => {
                self.status = Status::Error(e);
                cx.notify();
                return;
            }
        };
        self.status = Status::Busy("Introspecting both schemas…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let source = load_side(src).await?;
                let target = load_side(tgt).await?;
                Ok((source, target))
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((source, target)) => this.show(source, target, window, cx),
                Err(e) => {
                    this.status = Status::Error(e.to_string());
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn show(&mut self, source: Side, target: Side, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = target
            .endpoint
            .as_ref()
            .or(source.endpoint.as_ref())
            .map_or(Dialect::Postgres, |(e, _)| e.dialect());
        let target_schema = target.objects.schema.clone();
        let diff = compare_schemas(
            dialect,
            Some(&target_schema),
            &source.objects,
            &target.objects,
        );
        let items = diff_items(&diff);
        let checked = vec![true; items.len()];
        let recreated = items.iter().filter(|i| i.note.is_some()).count();
        self.status = Status::Info(if items.is_empty() {
            "0 differences — the schemas match.".into()
        } else {
            format!(
                "{} object(s) differ{} ({} change(s)).",
                items.len() - recreated,
                if recreated > 0 {
                    format!(", {recreated} dependent view(s) re-created")
                } else {
                    String::new()
                },
                diff.changes.len()
            )
        });
        // The first item of the tree (grouped by object kind).
        self.selected = (0..items.len()).min_by_key(|&i| (items[i].object, i));
        self.comparison = Some(Comparison {
            source,
            target,
            dialect,
            target_schema,
            diff,
            items,
            checked,
        });
        self.regenerate(window, cx);
    }

    fn regenerate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &self.comparison {
            Some(c) => {
                let header = format!(
                    "Migration: {} → {}\nGenerated by Tabula Schema Compare.",
                    c.source.label, c.target.label
                );
                migration_script(&c.diff, &c.items, &c.checked, &header)
            }
            None => String::new(),
        };
        self.script
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
    }

    fn file_path(&self, cx: &App) -> Option<PathBuf> {
        let text = self.file.read(cx).value().trim().to_string();
        (!text.is_empty()).then(|| PathBuf::from(text))
    }

    fn save_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.script.read(cx).value().to_string();
        save_text(self.file_path(cx), "migration.sql", text, window, cx);
    }

    fn save_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let src = match self.source.resolve(cx) {
            Ok(Resolved::Connection { .. }) => self.source.resolve(cx).ok(),
            Ok(Resolved::Snapshot(_)) => {
                self.status = Status::Error("The source is already a snapshot.".into());
                cx.notify();
                return;
            }
            Err(e) => {
                self.status = Status::Error(e);
                cx.notify();
                return;
            }
        };
        let Some(src) = src else { return };
        let path = self.file_path(cx);
        self.status = Status::Busy("Introspecting the source…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move { load_side(src).await }).await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(side) => match serde_json::to_string_pretty(&side.objects) {
                        Ok(json) => {
                            let name = format!("{}-snapshot.json", side.objects.schema);
                            this.status = Status::Info(format!(
                                "Snapshot of {} ({} tables) — saving…",
                                side.label,
                                side.objects.tables.len()
                            ));
                            save_text(path, &name, json, window, cx);
                        }
                        Err(e) => this.status = Status::Error(e.to_string()),
                    },
                    Err(e) => this.status = Status::Error(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn open_in_console(&mut self, cx: &mut Context<Self>) {
        let sql = self.script.read(cx).value().to_string();
        cx.emit(ToolEvent::OpenInConsole {
            title: Some("Migration".into()),
            sql,
            run: false,
        });
    }

    fn confirm_apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = &self.comparison else { return };
        let Some((endpoint, database)) = c.target.endpoint.clone() else {
            self.status = Status::Error("The target is a snapshot: nothing to apply to.".into());
            cx.notify();
            return;
        };
        let sql = self.script.read(cx).value().to_string();
        let statements: Vec<String> = tabula_sql::split(&sql, c.dialect)
            .into_iter()
            .map(|s| s.text)
            .collect();
        if statements.is_empty() {
            self.status = Status::Error("The script has no statements.".into());
            cx.notify();
            return;
        }
        let warnings = sql.matches("-- WARNING: data loss").count();
        let transactional = c.dialect != Dialect::MySql;
        let description = format!(
            "Run {} statement(s) on {}{}.{}",
            statements.len(),
            c.target.label,
            if transactional {
                " in one transaction"
            } else {
                " (MySQL: DDL is not transactional)"
            },
            if warnings > 0 {
                format!("\n\n{warnings} statement(s) may LOSE DATA.")
            } else {
                String::new()
            }
        );
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            let statements = statements.clone();
            let endpoint = endpoint.clone();
            let database = database.clone();
            alert
                .ok_variant(if warnings > 0 {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                })
                .title("Apply migration")
                .description(description.clone())
                .show_cancel(true)
                .ok_text("Apply")
                .on_ok(move |_, window, cx| {
                    let (statements, endpoint, database) =
                        (statements.clone(), endpoint.clone(), database.clone());
                    this.update(cx, |this, cx| {
                        this.apply(endpoint, database, statements, window, cx)
                    })
                    .ok();
                    true
                })
        });
    }

    fn apply(
        &mut self,
        endpoint: Endpoint,
        database: Option<String>,
        statements: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.status = Status::Busy(format!("Applying {} statement(s)…", statements.len()));
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let opened = endpoint.open(database).await?;
                super::run_script(opened.conn, statements).await
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(n) => {
                    notify(window, cx, format!("Applied {n} statement(s)."), false);
                    this.compare(window, cx);
                }
                Err(e) => {
                    this.status = Status::Error(format!("Apply failed: {e}"));
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    // ----- rendering ------------------------------------------------------

    fn render_tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mut list = v_flex().gap_0p5();
        if let Some(c) = &self.comparison {
            for object in ObjectKind::ALL {
                let mut entries: Vec<(usize, &DiffItem)> = c
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| i.object == object)
                    .collect();
                if entries.is_empty() {
                    continue;
                }
                let order = |k: ItemKind| match k {
                    ItemKind::Added => 0,
                    ItemKind::Removed => 1,
                    ItemKind::Changed => 2,
                };
                entries.sort_by_key(|(ix, i)| (order(i.kind), *ix));
                list = list.child(
                    div()
                        .pt_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(format!("{} ({})", object.plural(), entries.len())),
                );
                for (ix, item) in entries {
                    let selected = self.selected == Some(ix);
                    let loss = !item.data_loss.is_empty();
                    let (mark, color) = match item.kind {
                        ItemKind::Added => ("+", theme.success),
                        ItemKind::Removed => ("−", theme.danger),
                        ItemKind::Changed => ("~", theme.warning),
                    };
                    list = list.child(
                        h_flex()
                            .id(("sc-item", ix))
                            .gap_1()
                            .px_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .when(selected, |d| d.bg(theme.accent))
                            .child(
                                Checkbox::new(("sc-check", ix))
                                    .small()
                                    .checked(c.checked[ix])
                                    .on_click(cx.listener(
                                        move |this, checked: &bool, window, cx| {
                                            if let Some(c) = this.comparison.as_mut() {
                                                c.checked[ix] = *checked;
                                            }
                                            this.regenerate(window, cx);
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .w(px(10.))
                                    .flex_none()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(color)
                                    .child(mark),
                            )
                            .child(div().text_sm().truncate().child(item.name.clone()))
                            .when(item.note.is_some(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("re-created"),
                                )
                            })
                            .when(loss, |d| {
                                d.child(div().text_xs().text_color(theme.danger).child("data loss"))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = Some(ix);
                                cx.notify();
                            })),
                    );
                }
            }
        }
        div()
            .id("sc-tree")
            .w(px(260.))
            .flex_none()
            .h_full()
            .p_1()
            .border_r_1()
            .border_color(theme.border)
            .overflow_y_scroll()
            .child(list)
    }

    fn render_ddl(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let (left, right, warnings) = match (&self.comparison, self.selected) {
            (Some(c), Some(ix)) if ix < c.items.len() => {
                let item = &c.items[ix];
                let ddl = |objects: &SchemaObjects| {
                    object_ddl(
                        c.dialect,
                        Some(&c.target_schema),
                        objects,
                        item.object,
                        &item.name,
                    )
                };
                // Show the source re-qualified for the target schema, so only
                // real differences are marked.
                let source = ddl(&c.source.objects)
                    .map(|sql| {
                        let from = &c.source.objects.schema;
                        if from.is_empty() || *from == c.target_schema {
                            sql
                        } else {
                            // Bare when it needs no quotes, as servers print it.
                            let t = &c.target_schema;
                            let plain = t
                                .starts_with(|ch: char| ch.is_ascii_lowercase() || ch == '_')
                                && t.chars().all(|ch| {
                                    ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'
                                });
                            let q = if plain {
                                t.clone()
                            } else {
                                quote_ident(c.dialect, t)
                            };
                            requalify(&sql, from, Some(&q), c.dialect)
                        }
                    })
                    .unwrap_or_else(|| "-- (not present)".into());
                let target = ddl(&c.target.objects).unwrap_or_else(|| "-- (not present)".into());
                let mut notes = item.data_loss.clone();
                notes.extend(item.note.clone());
                (source, target, notes)
            }
            _ => (String::new(), String::new(), Vec::new()),
        };
        let pane = |title: &str, text: &str, other: &str, color: Hsla, id: &'static str| {
            let marks = changed_lines(text, other);
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(
                    div()
                        .px_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .id(id)
                        .flex_1()
                        .overflow_scroll()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .children(text.lines().zip(marks).map(|(line, changed)| {
                            div()
                                .px_1()
                                .whitespace_nowrap()
                                .when(changed, |d| d.bg(color.opacity(0.25)))
                                .child(if line.is_empty() {
                                    " ".to_owned()
                                } else {
                                    line.to_owned()
                                })
                        })),
                )
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(!warnings.is_empty(), |this| {
                this.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(format!("⚠ {}", warnings.join("; "))),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .child(pane("Source", &left, &right, theme.success, "sc-ddl-src"))
                    .child(pane("Target", &right, &left, theme.danger, "sc-ddl-tgt")),
            )
    }
}

async fn load_side(resolved: Resolved) -> tabula_core::Result<Side> {
    match resolved {
        Resolved::Snapshot(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| tabula_core::Error::Config(format!("{}: {e}", path.display())))?;
            let objects: SchemaObjects = serde_json::from_str(&text).map_err(|e| {
                tabula_core::Error::Config(format!("{} is not a snapshot: {e}", path.display()))
            })?;
            Ok(Side {
                label: format!("snapshot {}", path.display()),
                objects,
                endpoint: None,
            })
        }
        Resolved::Connection {
            endpoint,
            database,
            schema,
            ..
        } => {
            let opened = endpoint.clone().open(database.clone()).await?;
            let objects = tabula_introspect::introspect_schema(&*opened.conn, &schema).await?;
            let label = match &database {
                Some(db) => format!("{} / {db} / {schema}", endpoint.label()),
                None => format!("{} / {schema}", endpoint.label()),
            };
            Ok(Side {
                objects,
                endpoint: Some((endpoint, database)),
                label,
            })
        }
    }
}

impl Render for SchemaComparePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy();
        let has_result = self.comparison.is_some();
        let can_apply = self
            .comparison
            .as_ref()
            .is_some_and(|c| c.target.endpoint.is_some() && !c.items.is_empty());
        let (status, color) = match &self.status {
            Status::Idle => (
                "Pick a source and a target, then Compare. The target is changed to match the source."
                    .to_string(),
                theme.muted_foreground,
            ),
            Status::Busy(s) => (s.clone(), theme.muted_foreground),
            Status::Info(s) => (s.clone(), theme.success),
            Status::Error(s) => (s.clone(), theme.danger),
        };
        let script_warnings = self
            .comparison
            .as_ref()
            .map(|c| {
                c.items
                    .iter()
                    .zip(&c.checked)
                    .filter(|(i, on)| **on && !i.data_loss.is_empty())
                    .count()
            })
            .unwrap_or(0);
        let src_row = self.source.render("Source", cx);
        let tgt_row = self.target.render("Target", cx);
        v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                v_flex()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(src_row)
                    .child(tgt_row)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("sc-compare")
                                    .small()
                                    .primary()
                                    .label("Compare")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.compare(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("sc-snapshot")
                                    .small()
                                    .label("Save snapshot…")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_snapshot(window, cx)
                                    })),
                            )
                            .child(div().w(px(300.)).child(Input::new(&self.file).small()))
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(color)
                                    .truncate()
                                    .child(status),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_tree(cx))
                    .child(self.render_ddl(cx)),
            )
            .child(
                v_flex()
                    .h(px(250.))
                    .flex_none()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .child(div().text_sm().font_semibold().child("Migration script"))
                            .when(script_warnings > 0, |this| {
                                this.child(div().text_xs().text_color(theme.danger).child(format!(
                                    "⚠ {script_warnings} selected object(s) may lose data — see WARNING lines"
                                )))
                            })
                            .child(div().flex_1())
                            .child(
                                Button::new("sc-save")
                                    .small()
                                    .label("Save script…")
                                    .disabled(!has_result)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_script(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("sc-console")
                                    .small()
                                    .label("Open in console")
                                    .disabled(!has_result)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.open_in_console(cx)),
                                    ),
                            )
                            .child(
                                Button::new("sc-apply")
                                    .small()
                                    .danger()
                                    .label("Apply")
                                    .disabled(!can_apply || busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_apply(window, cx)
                                    })),
                            ),
                    )
                    .child(div().flex_1().min_h_0().px_2().pb_2().child(Editor::new(&self.script).h_full())),
            )
    }
}
