//! Data Transfer tool tab: copy several tables of a schema of the current
//! connection to another (or the same) connection. Missing tables are
//! created with mapped column types (PostgreSQL ⇄ MySQL ⇄ SQLite), rows are
//! copied in foreign-key dependency order (optionally several tables at
//! once), foreign keys are added after the data, and every table's row count
//! is verified. Configurations can be saved as presets and re-run.

use crate::pick;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::{ConnectionConfig, Error};

use super::endpoint::{
    Endpoint, EndpointId, EndpointPicker, Resolved, current_defaults, endpoint_choices, notify,
};
use super::multi::{self, MultiOptions, MultiRun, Opener, TableState};
use super::presets::{self, TransferPreset};
use crate::connection_manager::Choice;
use crate::runtime;
use crate::tools::{ToolContext, ToolEvent};

enum Status {
    Idle,
    Busy(String),
    Info(String),
    Error(String),
}

pub struct TransferPanel {
    ctx: ToolContext,
    database: Entity<InputState>,
    schema: Entity<InputState>,
    target: EndpointPicker,
    batch: Entity<InputState>,
    parallel: Entity<InputState>,
    preset_name: Entity<InputState>,
    preset: Entity<SelectState<Vec<Choice<String>>>>,
    /// Tables of the source schema and whether they are selected.
    tables: Vec<(String, bool)>,
    create: bool,
    truncate: bool,
    foreign_keys: bool,
    ddl: Entity<EditorState>,
    status: Status,
    run: Option<MultiRun>,
    started: Option<Instant>,
    run_when_ready: bool,
    _task: Option<Task<()>>,
    _poll: Option<Task<()>>,
}

impl EventEmitter<ToolEvent> for TransferPanel {}

fn preset_choices() -> Vec<Choice<String>> {
    presets::list(presets::TRANSFER)
        .into_iter()
        .map(|n| Choice::new(n.clone(), n))
        .collect()
}

/// A URL endpoint as stored in a preset (no password).
fn url_key(url: &str) -> String {
    ConnectionConfig::from_url(url)
        .map(|c| c.display_target())
        .unwrap_or_default()
}

fn endpoint_key(id: &EndpointId) -> String {
    match id {
        EndpointId::Current | EndpointId::Snapshot => "current".into(),
        EndpointId::Saved(id) => format!("saved:{id}"),
        EndpointId::Url(url) => format!("url:{}", url_key(url)),
    }
}

impl TransferPanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (db, schema) = current_defaults(&ctx, cx);
        let field = |placeholder: &'static str,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let database = field("database (default)", db.unwrap_or_default(), window, cx);
        let schema = field("schema", schema, window, cx);
        let batch = field("batch size", "1000".into(), window, cx);
        let parallel = field("parallel", "1".into(), window, cx);
        let preset_name = field("preset name", String::new(), window, cx);
        let preset =
            cx.new(|cx| SelectState::new(preset_choices(), Some(IndexPath::new(0)), window, cx));
        let target = EndpointPicker::new("tr-tgt", ctx.clone(), false, false, window, cx);
        let ddl = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        Self {
            ctx,
            database,
            schema,
            target,
            batch,
            parallel,
            preset_name,
            preset,
            tables: Vec::new(),
            create: true,
            truncate: false,
            foreign_keys: true,
            ddl,
            status: Status::Idle,
            run: None,
            started: None,
            run_when_ready: false,
            _task: None,
            _poll: None,
        }
    }

    fn text(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.status = Status::Error(message.into());
        self.run_when_ready = false;
        cx.notify();
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    fn source_database(&self, cx: &App) -> Option<String> {
        Some(self.text(&self.database, cx)).filter(|s| !s.is_empty())
    }

    fn load_tables(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let schema = self.text(&self.schema, cx);
        let database = self.source_database(cx);
        let ctx = self.ctx.clone();
        self.status = Status::Busy("Reading the tables…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let conn = ctx.open(database).await?;
                conn.list_tables(&schema).await
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(list) => {
                    let previous: Vec<String> = this
                        .tables
                        .iter()
                        .filter(|(_, s)| *s)
                        .map(|(n, _)| n.clone())
                        .collect();
                    let keep = !previous.is_empty();
                    this.tables = list
                        .into_iter()
                        .filter(|t| t.kind == tabula_core::TableKind::Table)
                        .map(|t| {
                            let selected = !keep || previous.contains(&t.name);
                            (t.name, selected)
                        })
                        .collect();
                    this.status = Status::Info(format!(
                        "{} table(s); choose the tables to copy.",
                        this.tables.len()
                    ));
                    if this.run_when_ready {
                        this.run_when_ready = false;
                        this.start(window, cx);
                    }
                    cx.notify();
                }
                Err(e) => this.fail(e.to_string(), cx),
            })
            .ok();
        }));
    }

    fn options(&self, cx: &App) -> Result<(MultiOptions, Endpoint, Option<String>), String> {
        let tables: Vec<String> = self
            .tables
            .iter()
            .filter(|(_, s)| *s)
            .map(|(n, _)| n.clone())
            .collect();
        if tables.is_empty() {
            return Err("Load the tables and select at least one.".into());
        }
        let batch_size: usize = match self.text(&self.batch, cx).parse() {
            Ok(n) if n > 0 => n,
            _ => return Err("The batch size must be a positive number.".into()),
        };
        let parallel: usize = match self.text(&self.parallel, cx).parse() {
            Ok(n) if (1..=8).contains(&n) => n,
            _ => return Err("Parallel must be between 1 and 8.".into()),
        };
        let Resolved::Connection {
            endpoint,
            database,
            schema,
            ..
        } = self.target.resolve(cx)?
        else {
            return Err("The target must be a connection.".into());
        };
        Ok((
            MultiOptions {
                source_schema: self.text(&self.schema, cx),
                target_schema: schema,
                tables,
                batch_size,
                create_missing: self.create,
                truncate: self.truncate,
                foreign_keys: self.foreign_keys,
                parallel,
            },
            endpoint,
            database,
        ))
    }

    fn openers(&self, cx: &App, endpoint: Endpoint, database: Option<String>) -> (Opener, Opener) {
        let ctx = self.ctx.clone();
        let source_db = self.source_database(cx);
        let open_source: Opener = Arc::new(move || {
            let (ctx, db) = (ctx.clone(), source_db.clone());
            Box::pin(async move {
                let conn = ctx.open(db).await?;
                Ok((
                    conn,
                    Arc::new(ctx.source.clone()) as Arc<dyn std::any::Any + Send + Sync>,
                ))
            })
        });
        let open_target: Opener = Arc::new(move || {
            let (endpoint, db) = (endpoint.clone(), database.clone());
            Box::pin(async move {
                let opened = endpoint.open(db).await?;
                let conn = opened.conn.clone();
                Ok((
                    conn,
                    Arc::new(opened) as Arc<dyn std::any::Any + Send + Sync>,
                ))
            })
        });
        (open_source, open_target)
    }

    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (options, endpoint, database) = match self.options(cx) {
            Ok(o) => o,
            Err(e) => return self.fail(e, cx),
        };
        let (open_source, open_target) = self.openers(cx, endpoint, database);
        self.status = Status::Busy("Reading the source tables and the target…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let (src, _a) = open_source().await?;
                let (tgt, _b) = open_target().await?;
                let plan = multi::plan(&*src, &*tgt, &options).await?;
                Ok(plan.script(&options))
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(script) => {
                    this.ddl.update(cx, |e, cx| e.set_value(script, window, cx));
                    this.status = Status::Info(
                        "Plan: tables created in dependency order, data copied, then foreign keys added."
                            .into(),
                    );
                    cx.notify();
                }
                Err(e) => this.fail(e.to_string(), cx),
            })
            .ok();
        }));
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let endpoint = match self.options(cx) {
            Ok((_, endpoint, _)) => endpoint,
            Err(e) => return self.fail(e, cx),
        };
        let description = format!("This transfer writes rows into {}.", endpoint.label());
        let this = cx.entity().downgrade();
        super::confirm_production(
            window,
            cx,
            endpoint.is_production(),
            description,
            move |window, cx| {
                this.update(cx, |this, cx| this.start_now(window, cx)).ok();
            },
        );
    }

    fn start_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (options, endpoint, database) = match self.options(cx) {
            Ok(o) => o,
            Err(e) => return self.fail(e, cx),
        };
        let (open_source, open_target) = self.openers(cx, endpoint, database);
        let state = MultiRun::default();
        self.run = Some(state.clone());
        self.started = Some(Instant::now());
        self.status = Status::Busy("Transferring…".into());
        cx.notify();
        self._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let running = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        this.busy()
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
        let task_state = state.clone();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result =
                runtime::run(multi::run(open_source, open_target, options, task_state)).await;
            this.update(cx, |this, cx| {
                let secs = this.started.map_or(0.0, |s| s.elapsed().as_secs_f64());
                this.status = match result {
                    Ok(()) => {
                        let tables = state.tables.lock().unwrap();
                        let ok = tables.iter().filter(|t| t.ok()).count();
                        let rows: u64 = tables.iter().filter_map(|t| t.verified).sum();
                        if ok == tables.len() {
                            Status::Info(format!(
                                "Transferred {ok} table(s), {rows} row(s), counts verified ({secs:.1} s)."
                            ))
                        } else {
                            Status::Error(format!(
                                "{ok} of {} table(s) transferred and verified; see the table list and log ({secs:.1} s).",
                                tables.len()
                            ))
                        }
                    }
                    Err(Error::Cancelled) => Status::Error("Cancelled.".into()),
                    Err(e) => Status::Error(format!("Transfer failed: {e}")),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn current_preset(&self, cx: &App) -> TransferPreset {
        let target = self
            .target
            .select
            .read(cx)
            .selected_value()
            .map(endpoint_key)
            .unwrap_or_else(|| "current".into());
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        TransferPreset {
            source_database: self.text(&self.database, cx),
            source_schema: self.text(&self.schema, cx),
            tables: self
                .tables
                .iter()
                .filter(|(_, s)| *s)
                .map(|(n, _)| n.clone())
                .collect(),
            target,
            target_database: text(&self.target.database),
            target_schema: text(&self.target.schema),
            create_missing: self.create,
            truncate: self.truncate,
            foreign_keys: self.foreign_keys,
            parallel: self.text(&self.parallel, cx).parse().unwrap_or(1),
            batch_size: self.text(&self.batch, cx).parse().unwrap_or(1000),
        }
    }

    fn save_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.text(&self.preset_name, cx);
        let preset = self.current_preset(cx);
        match presets::save(presets::TRANSFER, &name, &preset) {
            Ok(path) => {
                let items = preset_choices();
                let ix = items.iter().position(|c| c.value == name);
                self.preset.update(cx, |s, cx| {
                    s.set_items(items, window, cx);
                    s.set_selected_index(ix.map(IndexPath::new), window, cx);
                });
                notify(
                    window,
                    cx,
                    format!("Saved preset {}", path.display()),
                    false,
                );
            }
            Err(e) => notify(window, cx, e, true),
        }
    }

    fn load_preset(&mut self, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.preset.read(cx).selected_value().cloned() else {
            return self.fail("Choose a preset (save one first).", cx);
        };
        let p: TransferPreset = match presets::load(presets::TRANSFER, &name) {
            Ok(p) => p,
            Err(e) => return self.fail(e, cx),
        };
        let set =
            |input: &Entity<InputState>, v: String, window: &mut Window, cx: &mut Context<Self>| {
                input.update(cx, |i, cx| i.set_value(v, window, cx));
            };
        set(&self.database, p.source_database, window, cx);
        set(&self.schema, p.source_schema, window, cx);
        set(&self.target.database, p.target_database, window, cx);
        set(&self.target.schema, p.target_schema, window, cx);
        set(&self.batch, p.batch_size.max(1).to_string(), window, cx);
        set(&self.parallel, p.parallel.max(1).to_string(), window, cx);
        set(&self.preset_name, name, window, cx);
        let choices = endpoint_choices(false);
        match choices
            .iter()
            .position(|c| endpoint_key(&c.value) == p.target)
        {
            Some(ix) => self.target.select.update(cx, |s, cx| {
                s.set_selected_index(Some(IndexPath::new(ix)), window, cx)
            }),
            None => {
                return self.fail(
                    format!(
                        "The preset's target ({}) is not available (connection removed or URL not set).",
                        p.target
                    ),
                    cx,
                );
            }
        }
        self.create = p.create_missing;
        self.truncate = p.truncate;
        self.foreign_keys = p.foreign_keys;
        self.tables = p.tables.into_iter().map(|t| (t, true)).collect();
        self.run_when_ready = run;
        // Refresh the table list (keeps the preset's selection).
        self.load_tables(window, cx);
    }
}

impl Render for TransferPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy();
        let (status, color) = match &self.status {
            Status::Idle => (
                "Load the tables of the source schema, choose them, pick the target, Preview plan / Run."
                    .to_string(),
                theme.muted_foreground,
            ),
            Status::Busy(s) => (
                format!(
                    "{s} {:.0} s",
                    self.started.map_or(0.0, |t| t.elapsed().as_secs_f64())
                ),
                theme.muted_foreground,
            ),
            Status::Info(s) => (s.clone(), theme.success),
            Status::Error(s) => (s.clone(), theme.danger),
        };
        let target_row = self.target.render("Target", cx);
        let label = |t: &'static str| div().text_sm().child(t);
        let statuses = self
            .run
            .as_ref()
            .map(|r| r.tables.lock().unwrap().clone())
            .unwrap_or_default();
        let log = self
            .run
            .as_ref()
            .map(|r| r.log.lock().unwrap().join("\n"))
            .unwrap_or_default();
        let selected = self.tables.iter().filter(|(_, s)| *s).count();

        let table_rows = self.tables.iter().enumerate().map(|(i, (name, on))| {
            let st = statuses.iter().find(|s| &s.name == name);
            let cell =
                |w: f32, text: String| div().w(px(w)).flex_none().text_xs().truncate().child(text);
            let state_color = match st.map(|s| &s.state) {
                Some(TableState::Done) if st.is_some_and(|s| s.ok()) => theme.success,
                Some(TableState::Failed(_)) | Some(TableState::Done) => theme.danger,
                _ => theme.foreground,
            };
            h_flex()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div().w(px(170.)).flex_none().child(
                        Checkbox::new(SharedString::from(format!("tr-t-{i}")))
                            .small()
                            .label(name.clone())
                            .checked(*on)
                            .on_click(cx.listener(move |this, v: &bool, _, cx| {
                                if let Some(t) = this.tables.get_mut(i) {
                                    t.1 = *v;
                                }
                                cx.notify();
                            })),
                    ),
                )
                .child({
                    let label = st.map_or(String::new(), |s| {
                        let mut l = s.state.label();
                        if s.created {
                            l.push_str(" · created");
                        }
                        l
                    });
                    // Errors are long: the cell truncates, the tooltip shows all.
                    let tip = SharedString::from(label.clone());
                    div()
                        .id(("tr-state", i))
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .truncate()
                        .text_color(state_color)
                        .when(!tip.is_empty(), |this| {
                            this.tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                    .build(window, cx)
                            })
                        })
                        .child(label)
                })
                .child(cell(
                    85.,
                    st.and_then(|s| s.source_rows)
                        .map_or(String::new(), |n| format!("source {n}")),
                ))
                .child(cell(
                    80.,
                    st.map_or(String::new(), |s| {
                        format!("read {}", s.rows.load(Ordering::Relaxed))
                    }),
                ))
                .child(cell(
                    95.,
                    st.and_then(|s| s.verified)
                        .map_or(String::new(), |n| format!("verified {n}")),
                ))
                .child(cell(
                    14.,
                    match st {
                        Some(s) if s.ok() => "✓".into(),
                        Some(s) if matches!(s.state, TableState::Failed(_)) => "✗".into(),
                        _ => String::new(),
                    },
                ))
        });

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
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(56.)).text_sm().font_semibold().child("Source"))
                            .child(
                                div()
                                    .w(px(220.))
                                    .text_sm()
                                    .truncate()
                                    .child(format!("Current: {}", self.ctx.source.display_name())),
                            )
                            .child(pick::field(
                                "tr-db-pick",
                                &self.database,
                                130.,
                                "Pick a database",
                                pick::databases(&self.ctx),
                            ))
                            .child(pick::field(
                                "tr-schema-pick",
                                &self.schema,
                                120.,
                                "Pick a schema",
                                pick::schemas(&self.ctx, Some(self.database.clone())),
                            ))
                            .child(
                                Button::new("tr-load")
                                    .small()
                                    .label("Load tables")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.load_tables(window, cx)
                                    })),
                            ),
                    )
                    .child(target_row)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(56.)))
                            .child(
                                Checkbox::new("tr-create")
                                    .small()
                                    .label("Create missing tables")
                                    .checked(self.create)
                                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                                        this.create = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("tr-fks")
                                    .small()
                                    .label("Add foreign keys after")
                                    .checked(self.foreign_keys)
                                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                                        this.foreign_keys = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("tr-truncate")
                                    .small()
                                    .label("Empty existing tables first")
                                    .checked(self.truncate)
                                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                                        this.truncate = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(label("Parallel"))
                            .child(pick::field(
                                "tr-parallel-pick",
                                &self.parallel,
                                56.,
                                "Tables copied at the same time",
                                pick::fixed(pick::PARALLEL),
                            ))
                            .child(label("Batch"))
                            .child(pick::field(
                                "tr-batch-pick",
                                &self.batch,
                                70.,
                                "Rows per INSERT batch",
                                pick::fixed(pick::BATCH_SIZES),
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(56.)))
                            .child(
                                Button::new("tr-plan")
                                    .small()
                                    .label("Preview plan")
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.preview(window, cx)),
                                    ),
                            )
                            .child(
                                Button::new("tr-run")
                                    .small()
                                    .primary()
                                    .label("Run transfer")
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.start(window, cx)),
                                    ),
                            )
                            .child(
                                Button::new("tr-cancel")
                                    .small()
                                    .label("Cancel")
                                    .disabled(!busy || self.run.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(r) = &this.run {
                                            r.cancel.store(true, Ordering::Relaxed);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(div().w(px(16.)))
                            .child(label("Preset"))
                            .child(
                                div()
                                    .w(px(150.))
                                    .child(Input::new(&self.preset_name).small()),
                            )
                            .child(
                                Button::new("tr-preset-save")
                                    .small()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_preset(window, cx)
                                    })),
                            )
                            .child(div().w(px(150.)).child(Select::new(&self.preset).small()))
                            .child(
                                Button::new("tr-preset-load")
                                    .small()
                                    .label("Load")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.load_preset(false, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("tr-preset-run")
                                    .small()
                                    .label("Run preset")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.load_preset(true, window, cx)
                                    })),
                            ),
                    )
                    .child(div().text_sm().text_color(color).child(status)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p_2()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child(format!(
                                        "Tables ({selected} of {} selected)",
                                        self.tables.len()
                                    )))
                                    .child(
                                        Button::new("tr-all")
                                            .small()
                                            .ghost()
                                            .label("All")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.tables.iter_mut().for_each(|t| t.1 = true);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("tr-none")
                                            .small()
                                            .ghost()
                                            .label("None")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.tables.iter_mut().for_each(|t| t.1 = false);
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .id("tr-tables")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .child(v_flex().children(table_rows)),
                            )
                            .when(!log.is_empty(), |this| {
                                this.child(
                                    div()
                                        .id("tr-log")
                                        .h(px(110.))
                                        .flex_none()
                                        .overflow_y_scroll()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(log),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .w(px(380.))
                            .flex_none()
                            .h_full()
                            .border_l_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .text_sm()
                                    .font_semibold()
                                    .child("Plan (target DDL, types mapped)"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .px_2()
                                    .pb_2()
                                    .child(Editor::new(&self.ddl).h_full()),
                            ),
                    ),
            )
    }
}
