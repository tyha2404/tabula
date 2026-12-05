//! Import wizard tool tab: CSV / TSV / Excel (.xlsx/.xls/.ods) / JSON (array
//! or JSON Lines) file → preview → column mapping with per-column type
//! conversion (or a new table with inferred types) → batched import with
//! progress: append, truncate first or upsert by key; stop at the first bad
//! row (all or nothing) or skip bad rows (listed with row number and reason,
//! savable as CSV). Configurations can be saved as presets and re-run.

use crate::pick;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::{Error, Row, Value};
use tabula_transfer::{
    Conversion, CsvSource, DriverSink, ErrorPolicy, ExcelSource, ImportMode, JsonSource, RowError,
    RowSource, TransferOptions, TransferStats, run_transfer,
};

use super::endpoint::{
    Progress, Tracked, TsvSource, current_defaults, grid, notify, pick_file_into,
};
use super::logic::{Inferred, auto_map, create_table_sql, infer_types, normalize_name};
use super::presets::{self, ImportPreset, MappedColumn};
use crate::connection_manager::Choice;
use crate::runtime;
use crate::tools::{ToolContext, ToolEvent};

const PREVIEW_ROWS: usize = 100;

type MapSelect = Entity<SelectState<Vec<Choice<String>>>>;
type ConvSelect = Entity<SelectState<Vec<Choice<Conversion>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Csv,
    Tsv,
    Excel,
    Json,
}

impl FileKind {
    const ALL: [FileKind; 4] = [
        FileKind::Csv,
        FileKind::Tsv,
        FileKind::Excel,
        FileKind::Json,
    ];

    fn label(self) -> &'static str {
        match self {
            FileKind::Csv => "CSV",
            FileKind::Tsv => "TSV (tab separated)",
            FileKind::Excel => "Excel / ODS",
            FileKind::Json => "JSON / JSON Lines",
        }
    }

    fn key(self) -> &'static str {
        match self {
            FileKind::Csv => "csv",
            FileKind::Tsv => "tsv",
            FileKind::Excel => "excel",
            FileKind::Json => "json",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }

    /// Guess from the file extension.
    pub fn detect(path: &str) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        let ext = lower.rsplit('.').next().unwrap_or("");
        Some(match ext {
            "csv" => FileKind::Csv,
            "tsv" | "tab" => FileKind::Tsv,
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => FileKind::Excel,
            "json" | "jsonl" | "ndjson" => FileKind::Json,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Append,
    Truncate,
    Upsert,
}

impl Mode {
    fn key(self) -> &'static str {
        match self {
            Mode::Append => "append",
            Mode::Truncate => "truncate",
            Mode::Upsert => "upsert",
        }
    }
}

enum Status {
    Idle,
    Busy(String),
    Info(String),
    Error(String),
}

/// Result of a run.
struct Outcome {
    stats: TransferStats,
    failures: Vec<RowError>,
    failed: u64,
}

pub struct ImportPanel {
    ctx: ToolContext,
    path: Entity<InputState>,
    kind: Entity<SelectState<Vec<Choice<FileKind>>>>,
    sheet: Entity<SelectState<Vec<Choice<String>>>>,
    database: Entity<InputState>,
    schema: Entity<InputState>,
    table: Entity<InputState>,
    batch: Entity<InputState>,
    keys: Entity<InputState>,
    preset_name: Entity<InputState>,
    preset: Entity<SelectState<Vec<Choice<String>>>>,
    create: bool,
    mode: Mode,
    skip_bad: bool,
    ddl: Entity<EditorState>,
    file_columns: Vec<String>,
    preview: Vec<Row>,
    types: Vec<(Inferred, bool)>,
    table_columns: Vec<(String, String)>,
    mapping: Vec<(MapSelect, ConvSelect)>,
    /// Mapping of a loaded preset, applied once the columns are known.
    pending_mapping: Option<Vec<MappedColumn>>,
    /// Run as soon as a loaded preset's columns are known.
    run_when_ready: bool,
    status: Status,
    progress: Option<Progress>,
    outcome: Option<Outcome>,
    _task: Option<Task<()>>,
    _poll: Option<Task<()>>,
}

impl EventEmitter<ToolEvent> for ImportPanel {}

fn select<T: Clone + PartialEq + 'static>(
    items: Vec<Choice<T>>,
    selected: usize,
    window: &mut Window,
    cx: &mut Context<ImportPanel>,
) -> Entity<SelectState<Vec<Choice<T>>>> {
    cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx))
}

fn preset_choices() -> Vec<Choice<String>> {
    presets::list(presets::IMPORT)
        .into_iter()
        .map(|n| Choice::new(n.clone(), n))
        .collect()
}

impl ImportPanel {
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
        let path = field(
            "CSV / TSV / Excel / JSON file path",
            String::new(),
            window,
            cx,
        );
        let database = field("database (default)", db.unwrap_or_default(), window, cx);
        let schema = field("schema", schema, window, cx);
        let table = field("table", String::new(), window, cx);
        let batch = field("batch size", "1000".into(), window, cx);
        let keys = field(
            "key columns (default: primary key)",
            String::new(),
            window,
            cx,
        );
        let preset_name = field("preset name", String::new(), window, cx);
        let kind = select(
            FileKind::ALL
                .into_iter()
                .map(|k| Choice::new(k, k.label()))
                .collect(),
            0,
            window,
            cx,
        );
        let sheet = select(Vec::new(), 0, window, cx);
        let preset = select(preset_choices(), 0, window, cx);
        let ddl = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        Self {
            ctx,
            path,
            kind,
            sheet,
            database,
            schema,
            table,
            batch,
            keys,
            preset_name,
            preset,
            create: false,
            mode: Mode::Append,
            skip_bad: false,
            ddl,
            file_columns: Vec::new(),
            preview: Vec::new(),
            types: Vec::new(),
            table_columns: Vec::new(),
            mapping: Vec::new(),
            pending_mapping: None,
            run_when_ready: false,
            status: Status::Idle,
            progress: None,
            outcome: None,
            _task: None,
            _poll: None,
        }
    }

    fn text(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn set_text(
        &self,
        input: &Entity<InputState>,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        input.update(cx, |i, cx| i.set_value(value, window, cx));
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.status = Status::Error(message.into());
        self.run_when_ready = false;
        cx.notify();
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    fn file_kind(&self, cx: &App) -> FileKind {
        self.kind
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(FileKind::Csv)
    }

    fn sheet_name(&self, cx: &App) -> Option<String> {
        self.sheet.read(cx).selected_value().cloned()
    }

    fn set_kind(&mut self, kind: FileKind, window: &mut Window, cx: &mut Context<Self>) {
        let ix = FileKind::ALL.iter().position(|k| *k == kind).unwrap_or(0);
        self.kind.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(ix)), window, cx)
        });
    }

    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.text(&self.path, cx);
        if path.is_empty() {
            return self.fail("Enter a file path (or Browse…).", cx);
        }
        if self.pending_mapping.is_none()
            && let Some(kind) = FileKind::detect(&path)
            && kind != self.file_kind(cx)
        {
            self.set_kind(kind, window, cx);
        }
        let kind = self.file_kind(cx);
        let sheet = self.sheet_name(cx);
        self.status = Status::Busy("Reading the file…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let sheets = if kind == FileKind::Excel {
                    tabula_transfer::sheet_names(&path)?
                } else {
                    Vec::new()
                };
                let sheet = sheet.filter(|s| sheets.contains(s));
                let mut source = open_source(Path::new(&path), kind, sheet.as_deref())?;
                let columns = source.columns().await?;
                let rows = source.next_batch(PREVIEW_ROWS).await?;
                Ok((columns, rows, sheets, sheet))
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((columns, rows, sheets, sheet)) => {
                    let ix = sheet
                        .and_then(|s| sheets.iter().position(|n| *n == s))
                        .unwrap_or(0);
                    let items: Vec<Choice<String>> = sheets
                        .iter()
                        .map(|s| Choice::new(s.clone(), s.clone()))
                        .collect();
                    let has = !items.is_empty();
                    this.sheet.update(cx, |s, cx| {
                        s.set_items(items, window, cx);
                        s.set_selected_index(has.then(|| IndexPath::new(ix)), window, cx);
                    });
                    this.file_columns = columns.iter().map(|c| normalize_name(&c.name)).collect();
                    this.types = infer_types(&rows, this.file_columns.len());
                    this.preview = rows;
                    this.status = Status::Info(format!(
                        "{} column(s); showing the first {} row(s).",
                        this.file_columns.len(),
                        this.preview.len()
                    ));
                    if this.create {
                        this.generate_ddl(window, cx);
                        if this.run_when_ready {
                            this.run_when_ready = false;
                            this.run(window, cx);
                        }
                    } else if !this.table_columns.is_empty() {
                        this.rebuild_mapping(window, cx);
                    } else if this.pending_mapping.is_some() {
                        this.load_columns(window, cx);
                    }
                    cx.notify();
                }
                Err(e) => this.fail(e.to_string(), cx),
            })
            .ok();
        }));
    }

    fn generate_ddl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.text(&self.table, cx);
        if table.is_empty() {
            return self.fail("Enter the name of the new table.", cx);
        }
        if self.file_columns.is_empty() {
            return self.fail("Preview the file first.", cx);
        }
        let schema = self.text(&self.schema, cx);
        let ddl = create_table_sql(
            self.ctx.dialect(),
            (!schema.is_empty()).then_some(schema.as_str()),
            &table,
            &self.file_columns,
            &self.types,
        );
        self.ddl.update(cx, |e, cx| e.set_value(ddl, window, cx));
        cx.notify();
    }

    fn load_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.text(&self.table, cx);
        if table.is_empty() {
            return self.fail("Enter the target table.", cx);
        }
        let schema = self.text(&self.schema, cx);
        let database = Some(self.text(&self.database, cx)).filter(|s| !s.is_empty());
        let ctx = self.ctx.clone();
        self.status = Status::Busy("Reading the table's columns…".into());
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let conn = ctx.open(database).await?;
                tabula_introspect::introspect_table(&*conn, &schema, &table)
                    .await?
                    .ok_or_else(|| Error::Config(format!("table {schema}.{table} not found")))
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(t) => {
                    this.table_columns = t
                        .columns
                        .iter()
                        .map(|c| (c.name.clone(), c.type_name.clone()))
                        .collect();
                    this.rebuild_mapping(window, cx);
                    this.status = Status::Info(format!(
                        "Table has {} column(s); check the mapping and conversions.",
                        this.table_columns.len()
                    ));
                    if this.run_when_ready && !this.file_columns.is_empty() {
                        this.run_when_ready = false;
                        this.run(window, cx);
                    }
                    cx.notify();
                }
                Err(e) => this.fail(e.to_string(), cx),
            })
            .ok();
        }));
    }

    fn rebuild_mapping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names: Vec<String> = self.table_columns.iter().map(|(n, _)| n.clone()).collect();
        let auto = auto_map(&self.file_columns, &names);
        let pending = self.pending_mapping.take();
        let mut items = vec![Choice::new(String::new(), "(skip)")];
        items.extend(names.iter().map(|c| Choice::new(c.clone(), c.clone())));
        let conv_items: Vec<Choice<Conversion>> = Conversion::ALL
            .into_iter()
            .map(|c| Choice::new(c, c.label()))
            .collect();
        self.mapping = self
            .file_columns
            .iter()
            .enumerate()
            .map(|(fi, file_col)| {
                let preset = pending
                    .as_ref()
                    .and_then(|p| p.iter().find(|m| &m.file_column == file_col));
                let target = match preset {
                    Some(m) => names.iter().position(|n| *n == m.table_column),
                    None => auto[fi],
                };
                let conversion = match (preset, target) {
                    (Some(m), _) => Conversion::from_key(&m.conversion).unwrap_or_default(),
                    (None, Some(t)) => Conversion::for_type(&self.table_columns[t].1),
                    (None, None) => Conversion::Keep,
                };
                let conv_ix = Conversion::ALL
                    .iter()
                    .position(|c| *c == conversion)
                    .unwrap_or(0);
                (
                    select(items.clone(), target.map_or(0, |i| i + 1), window, cx),
                    select(conv_items.clone(), conv_ix, window, cx),
                )
            })
            .collect();
    }

    /// File column index → (table column, conversion).
    fn chosen_mapping(&self, cx: &App) -> Result<Vec<(usize, String, Conversion)>, String> {
        if self.mapping.len() != self.file_columns.len() {
            return Err("Load the table's columns first.".into());
        }
        let m: Vec<(usize, String, Conversion)> = self
            .mapping
            .iter()
            .enumerate()
            .filter_map(|(i, (s, c))| {
                s.read(cx)
                    .selected_value()
                    .filter(|v| !v.is_empty())
                    .map(|v| {
                        (
                            i,
                            v.clone(),
                            c.read(cx).selected_value().copied().unwrap_or_default(),
                        )
                    })
            })
            .collect();
        if m.is_empty() {
            return Err("Map at least one column.".into());
        }
        let mut names: Vec<&String> = m.iter().map(|(_, n, _)| n).collect();
        names.sort();
        names.dedup();
        if names.len() != m.len() {
            return Err("Two file columns are mapped to the same table column.".into());
        }
        Ok(m)
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let production = self.ctx.source.environment == tabula_core::Environment::Production;
        let what = match self.mode {
            Mode::Append => "appends rows to",
            Mode::Truncate => "EMPTIES, then fills",
            Mode::Upsert => "inserts or updates rows in",
        };
        let description = format!(
            "This import {what} {}.{} on {}.",
            self.text(&self.schema, cx),
            self.text(&self.table, cx),
            self.ctx.source.display_name()
        );
        let this = cx.entity().downgrade();
        super::confirm_production(window, cx, production, description, move |window, cx| {
            this.update(cx, |this, cx| this.run_now(window, cx)).ok();
        });
    }

    fn run_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.text(&self.path, cx);
        let table = self.text(&self.table, cx);
        let schema = self.text(&self.schema, cx);
        let database = Some(self.text(&self.database, cx)).filter(|s| !s.is_empty());
        if path.is_empty() || table.is_empty() {
            return self.fail("Enter the file and the target table.", cx);
        }
        if self.file_columns.is_empty() {
            return self.fail("Preview the file first.", cx);
        }
        let batch_size: usize = match self.text(&self.batch, cx).parse() {
            Ok(n) if n > 0 => n,
            _ => return self.fail("The batch size must be a positive number.", cx),
        };
        let create_sql = if self.create {
            let sql = self.ddl.read(cx).value().to_string();
            let stmts: Vec<String> = tabula_sql::split(&sql, self.ctx.dialect())
                .into_iter()
                .map(|s| s.text)
                .collect();
            if stmts.is_empty() {
                return self.fail("Generate (or write) the CREATE TABLE first.", cx);
            }
            Some(stmts)
        } else {
            None
        };
        let mapping = if self.create {
            None
        } else {
            match self.chosen_mapping(cx) {
                Ok(m) => Some(m),
                Err(e) => return self.fail(e, cx),
            }
        };
        let keys: Vec<String> = self
            .text(&self.keys, cx)
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let file_columns = self.file_columns.clone();
        let kind = self.file_kind(cx);
        let sheet = self.sheet_name(cx);
        let mode = match self.mode {
            Mode::Append => ImportMode::Append,
            Mode::Truncate => ImportMode::TruncateFirst,
            Mode::Upsert => ImportMode::Upsert,
        };
        let policy = if self.skip_bad {
            ErrorPolicy::Skip
        } else {
            ErrorPolicy::Stop
        };
        let ctx = self.ctx.clone();
        let progress = Progress::default();
        self.progress = Some(progress.clone());
        self.outcome = None;
        self.status = Status::Busy("Importing…".into());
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
        let task_progress = progress.clone();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let conn = ctx.open(database).await?;
                if let Some(stmts) = create_sql {
                    super::run_script(conn.clone(), stmts).await?;
                }
                let target = tabula_introspect::introspect_table(&*conn, &schema, &table)
                    .await?
                    .ok_or_else(|| {
                        Error::Config(format!(
                            "table {schema}.{table} not found (check its name in the DDL)"
                        ))
                    })?;
                let mapping = match mapping {
                    Some(m) => m,
                    None => {
                        // A new table: its columns, matched to the file's.
                        let names: Vec<String> =
                            target.columns.iter().map(|c| c.name.clone()).collect();
                        let auto = auto_map(&file_columns, &names);
                        let pairs: Vec<(usize, usize)> = if auto.iter().all(Option::is_some)
                            || names.len() != file_columns.len()
                        {
                            auto.iter()
                                .enumerate()
                                .filter_map(|(i, m)| m.map(|t| (i, t)))
                                .collect()
                        } else {
                            (0..names.len()).map(|i| (i, i)).collect()
                        };
                        pairs
                            .into_iter()
                            .map(|(i, t)| {
                                let c = &target.columns[t];
                                (i, c.name.clone(), Conversion::for_type(&c.type_name))
                            })
                            .collect()
                    }
                };
                let keys = if mode == ImportMode::Upsert && keys.is_empty() {
                    tabula_meta::primary_key_columns(&target)
                } else {
                    keys
                };
                let pick: Vec<usize> = mapping.iter().map(|(i, _, _)| *i).collect();
                let names: Vec<String> = mapping.iter().map(|(_, n, _)| n.clone()).collect();
                let conversions: Vec<Conversion> = mapping.iter().map(|(_, _, c)| *c).collect();
                let inner = open_source(Path::new(&path), kind, sheet.as_deref())?;
                let mut source = Tracked {
                    inner,
                    progress: task_progress,
                    pick: Some(pick),
                };
                let schema = (!schema.is_empty()).then_some(schema);
                let mut sink = DriverSink::new(conn, schema.as_deref(), &table)
                    .with_columns(names)
                    .with_conversions(conversions)
                    .with_key_columns(keys)
                    .with_error_policy(policy);
                let options = TransferOptions {
                    batch_size,
                    mode,
                    allow_failed_rows: policy == ErrorPolicy::Skip,
                };
                let stats = run_transfer(&mut source, &mut sink, &options).await?;
                Ok(Outcome {
                    stats,
                    failures: sink.failures().to_vec(),
                    failed: sink.failed_count(),
                })
            })
            .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(outcome) => {
                        let s = outcome.stats;
                        this.status = Status::Info(format!(
                            "Imported {} row(s) (read {}, verified {}, skipped {}).",
                            s.rows_written,
                            s.rows_read,
                            s.rows_verified
                                .map_or("n/a (upsert)".to_string(), |n| n.to_string()),
                            outcome.failed
                        ));
                        this.outcome = Some(outcome);
                    }
                    Err(Error::Cancelled) => {
                        this.status =
                            Status::Error("Cancelled — the import was rolled back.".into())
                    }
                    Err(e) => {
                        this.status = Status::Error(format!(
                            "Import failed and was rolled back (no rows kept): {e}"
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Write the skipped rows as CSV next to the imported file.
    fn save_failures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(outcome) = &self.outcome else {
            return;
        };
        let mut text = String::from("row,reason\r\n");
        for f in &outcome.failures {
            text.push_str(&format!(
                "{},\"{}\"\r\n",
                f.row,
                f.reason.replace('"', "\"\"")
            ));
        }
        let path = PathBuf::from(format!("{}.errors.csv", self.text(&self.path, cx)));
        let message = match std::fs::write(&path, text) {
            Ok(()) => (format!("Saved {}", path.display()), false),
            Err(e) => (format!("Cannot write {}: {e}", path.display()), true),
        };
        notify(window, cx, message.0, message.1);
    }

    fn current_preset(&self, cx: &App) -> ImportPreset {
        ImportPreset {
            path: self.text(&self.path, cx),
            format: self.file_kind(cx).key().into(),
            sheet: self.sheet_name(cx).unwrap_or_default(),
            database: self.text(&self.database, cx),
            schema: self.text(&self.schema, cx),
            table: self.text(&self.table, cx),
            create_table: self.create,
            mode: self.mode.key().into(),
            key_columns: self.text(&self.keys, cx),
            on_error: if self.skip_bad { "skip" } else { "stop" }.into(),
            batch_size: self.text(&self.batch, cx).parse().unwrap_or(1000),
            mapping: self
                .file_columns
                .iter()
                .zip(&self.mapping)
                .map(|(f, (s, c))| MappedColumn {
                    file_column: f.clone(),
                    table_column: s.read(cx).selected_value().cloned().unwrap_or_default(),
                    conversion: c
                        .read(cx)
                        .selected_value()
                        .copied()
                        .unwrap_or_default()
                        .key()
                        .into(),
                })
                .collect(),
        }
    }

    fn save_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.text(&self.preset_name, cx);
        let preset = self.current_preset(cx);
        match presets::save(presets::IMPORT, &name, &preset) {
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
        let p: ImportPreset = match presets::load(presets::IMPORT, &name) {
            Ok(p) => p,
            Err(e) => return self.fail(e, cx),
        };
        self.set_text(&self.path, p.path, window, cx);
        self.set_kind(
            FileKind::from_key(&p.format).unwrap_or(FileKind::Csv),
            window,
            cx,
        );
        let sheet = p.sheet;
        self.sheet.update(cx, |s, cx| {
            s.set_items(vec![Choice::new(sheet.clone(), sheet)], window, cx);
            s.set_selected_index(Some(IndexPath::new(0)), window, cx);
        });
        self.set_text(&self.database, p.database, window, cx);
        self.set_text(&self.schema, p.schema, window, cx);
        self.set_text(&self.table, p.table, window, cx);
        self.set_text(&self.keys, p.key_columns, window, cx);
        self.set_text(&self.batch, p.batch_size.max(1).to_string(), window, cx);
        self.set_text(&self.preset_name, name, window, cx);
        self.create = p.create_table;
        self.mode = match p.mode.as_str() {
            "truncate" => Mode::Truncate,
            "upsert" => Mode::Upsert,
            _ => Mode::Append,
        };
        self.skip_bad = p.on_error == "skip";
        self.table_columns.clear();
        self.mapping.clear();
        self.pending_mapping = Some(p.mapping);
        self.run_when_ready = run;
        self.preview(window, cx);
    }
}

/// A CSV, TSV, spreadsheet or JSON file.
enum FileSource {
    Csv(CsvSource),
    Tsv(TsvSource),
    Excel(Box<ExcelSource>),
    Json(JsonSource),
}

fn open_source(
    path: &Path,
    kind: FileKind,
    sheet: Option<&str>,
) -> tabula_core::Result<FileSource> {
    Ok(match kind {
        FileKind::Csv => FileSource::Csv(CsvSource::open(PathBuf::from(path), true)?),
        FileKind::Tsv => FileSource::Tsv(TsvSource::open(path)?),
        FileKind::Excel => FileSource::Excel(Box::new(ExcelSource::open(path, sheet, true)?)),
        FileKind::Json => FileSource::Json(JsonSource::open(path)?),
    })
}

#[async_trait::async_trait]
impl RowSource for FileSource {
    async fn columns(&mut self) -> tabula_core::Result<Vec<tabula_core::Column>> {
        match self {
            FileSource::Csv(s) => s.columns().await,
            FileSource::Tsv(s) => s.columns().await,
            FileSource::Excel(s) => s.columns().await,
            FileSource::Json(s) => s.columns().await,
        }
    }

    async fn next_batch(&mut self, max_rows: usize) -> tabula_core::Result<Vec<Row>> {
        match self {
            FileSource::Csv(s) => s.next_batch(max_rows).await,
            FileSource::Tsv(s) => s.next_batch(max_rows).await,
            FileSource::Excel(s) => s.next_batch(max_rows).await,
            FileSource::Json(s) => s.next_batch(max_rows).await,
        }
    }
}

impl Render for ImportPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy();
        let (status, color) = match &self.status {
            Status::Idle => (
                "1. Pick a file and Preview · 2. Choose the target table (map columns and conversions, or create it) · 3. Run"
                    .to_string(),
                theme.muted_foreground,
            ),
            Status::Busy(s) => (
                match &self.progress {
                    Some(p) => format!("{s} {} row(s) read", p.rows()),
                    None => s.clone(),
                },
                theme.muted_foreground,
            ),
            Status::Info(s) => (s.clone(), theme.success),
            Status::Error(s) => (s.clone(), theme.danger),
        };
        let path = self.path.clone();
        let label = |t: &'static str| div().text_sm().child(t);
        let is_excel = self.file_kind(cx) == FileKind::Excel;

        let mut right = v_flex().gap_1().p_2().size_full();
        if self.create {
            right =
                right
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("New table (edit as needed)"),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("imp-gen")
                                    .small()
                                    .label("Generate CREATE TABLE")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.generate_ddl(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(Editor::new(&self.ddl).h_full()),
                    );
        } else {
            right = right.child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child("Column mapping · conversion"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("imp-load")
                            .small()
                            .label("Load table columns")
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load_columns(window, cx)),
                            ),
                    ),
            );
            let rows = self
                .file_columns
                .iter()
                .zip(&self.mapping)
                .map(|(f, (sel, conv))| {
                    h_flex()
                        .gap_2()
                        .child(div().w(px(140.)).text_sm().truncate().child(f.clone()))
                        .child(div().text_sm().child("→"))
                        .child(div().w(px(170.)).child(Select::new(sel).small()))
                        .child(div().w(px(120.)).child(Select::new(conv).small()))
                });
            right = right.child(
                div()
                    .id("imp-mapping")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(v_flex().gap_1().children(rows)),
            );
        }

        let failures: Vec<(String, String)> = self
            .outcome
            .as_ref()
            .map(|o| {
                o.failures
                    .iter()
                    .take(1000)
                    .map(|f| (f.row.to_string(), f.reason.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let failed_total = self.outcome.as_ref().map_or(0, |o| o.failed);
        let failure_rows: Vec<Row> = failures
            .into_iter()
            .map(|(r, m)| vec![Value::Text(r), Value::Text(m)])
            .collect();

        let mode_button = |id: &'static str, text: &'static str, mode: Mode, current: Mode| {
            Checkbox::new(id)
                .small()
                .label(text)
                .checked(current == mode)
                .on_click(cx.listener(move |this, _: &bool, _, cx| {
                    this.mode = mode;
                    cx.notify();
                }))
        };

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
                            .child(label("File"))
                            .child(div().w(px(380.)).child(Input::new(&self.path).small()))
                            .child(
                                Button::new("imp-browse")
                                    .small()
                                    .ghost()
                                    .label("Browse…")
                                    .on_click(move |_, window, cx| pick_file_into(path.clone(), window, cx)),
                            )
                            .child(div().w(px(160.)).child(Select::new(&self.kind).small()))
                            .when(is_excel, |this| {
                                this.child(label("Sheet"))
                                    .child(div().w(px(130.)).child(Select::new(&self.sheet).small()))
                            })
                            .child(
                                Button::new("imp-preview")
                                    .small()
                                    .label("Preview")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(label("Target"))
                            .child(pick::field("imp-db-pick", &self.database, 130., "Pick a database", pick::databases(&self.ctx)))
                            .child(pick::field(
                                "imp-schema-pick",
                                &self.schema,
                                120.,
                                "Pick a schema",
                                pick::schemas(&self.ctx, Some(self.database.clone())),
                            ))
                            .child(pick::field(
                                "imp-table-pick",
                                &self.table,
                                160.,
                                "Pick an existing table (or type a new name)",
                                pick::tables(&self.ctx, Some(self.database.clone()), self.schema.clone()),
                            ))
                            .child(
                                Checkbox::new("imp-create").small()
                                    .label("Create new table")
                                    .checked(self.create)
                                    .on_click(cx.listener(|this, v: &bool, window, cx| {
                                        this.create = *v;
                                        if *v && !this.file_columns.is_empty() {
                                            this.generate_ddl(window, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(label("Batch"))
                            .child(pick::field("imp-batch-pick", &self.batch, 70., "Rows per INSERT batch", pick::fixed(pick::BATCH_SIZES))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(label("Mode"))
                            .child(mode_button("imp-append", "Append", Mode::Append, self.mode))
                            .child(mode_button("imp-truncate", "Truncate first", Mode::Truncate, self.mode))
                            .child(mode_button("imp-upsert", "Upsert by key", Mode::Upsert, self.mode))
                            .when(self.mode == Mode::Upsert, |this| {
                                this.child(div().w(px(220.)).child(pick::input_multi(
                                    "imp-keys-pick",
                                    &self.keys,
                                    "Pick the key columns that identify a row",
                                    pick::columns(
                                        &self.ctx,
                                        Some(self.database.clone()),
                                        self.schema.clone(),
                                        self.table.clone(),
                                    ),
                                )))
                            })
                            .child(div().w(px(12.)))
                            .child(label("On error"))
                            .child(
                                Checkbox::new("imp-stop").small()
                                    .label("Stop (all or nothing)")
                                    .checked(!self.skip_bad)
                                    .on_click(cx.listener(|this, _: &bool, _, cx| {
                                        this.skip_bad = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("imp-skip").small()
                                    .label("Skip bad rows")
                                    .checked(self.skip_bad)
                                    .on_click(cx.listener(|this, _: &bool, _, cx| {
                                        this.skip_bad = true;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("imp-run")
                                    .small()
                                    .primary()
                                    .label("Run import")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                            )
                            .child(
                                Button::new("imp-cancel")
                                    .small()
                                    .label("Cancel")
                                    .disabled(!busy || self.progress.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(p) = &this.progress {
                                            p.cancel();
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(div().w(px(16.)))
                            .child(label("Preset"))
                            .child(div().w(px(150.)).child(Input::new(&self.preset_name).small()))
                            .child(
                                Button::new("imp-preset-save")
                                    .small()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, window, cx| this.save_preset(window, cx))),
                            )
                            .child(div().w(px(150.)).child(Select::new(&self.preset).small()))
                            .child(
                                Button::new("imp-preset-load")
                                    .small()
                                    .label("Load")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.load_preset(false, window, cx))),
                            )
                            .child(
                                Button::new("imp-preset-run")
                                    .small()
                                    .label("Run preset")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.load_preset(true, window, cx))),
                            ),
                    )
                    .child(div().text_sm().text_color(color).child(status))
                    .when_some(self.outcome.as_ref().map(|o| o.stats), |this, s| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                            "TransferStats: read {} · written {} · skipped {} · verified in table {} · complete: {}",
                            s.rows_read,
                            s.rows_written,
                            s.rows_failed,
                            s.rows_verified.map_or("n/a".into(), |n| n.to_string()),
                            s.is_complete()
                        )))
                    }),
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
                            .p_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if self.types.is_empty() {
                                        "Preview".to_string()
                                    } else {
                                        format!(
                                            "Preview — inferred: {}",
                                            self.file_columns
                                                .iter()
                                                .zip(&self.types)
                                                .map(|(c, (t, _))| format!(
                                                    "{c} {}",
                                                    t.sql_type(self.ctx.dialect())
                                                ))
                                                .collect::<Vec<_>>()
                                                .join(", ")
                                        )
                                    }),
                            )
                            .child(div().flex_1().min_h_0().child(grid(
                                "imp-grid",
                                &self.file_columns,
                                &self
                                    .preview
                                    .iter()
                                    .map(|r| (None, r, Vec::new()))
                                    .collect::<Vec<_>>(),
                                cx,
                            )))
                            .when(failed_total > 0, |this| {
                                this.child(
                                    h_flex()
                                        .gap_2()
                                        .pt_1()
                                        .child(div().text_sm().font_semibold().text_color(theme.danger).child(
                                            format!("Skipped rows: {failed_total} (row = data row number in the file)"),
                                        ))
                                        .child(div().flex_1())
                                        .child(
                                            Button::new("imp-save-failures")
                                                .small()
                                                .label("Save as CSV")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.save_failures(window, cx)
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("imp-failures")
                                        .h(px(200.))
                                        .flex_none()
                                        .overflow_y_scroll()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .children(failure_rows.iter().map(|r| {
                                            h_flex()
                                                .gap_2()
                                                .border_b_1()
                                                .border_color(theme.border)
                                                .child(
                                                    div()
                                                        .w(px(70.))
                                                        .flex_none()
                                                        .text_xs()
                                                        .child(format!("row {}", r[0].display())),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(theme.danger)
                                                        .child(r[1].display().into_owned()),
                                                )
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(500.))
                            .flex_none()
                            .h_full()
                            .border_l_1()
                            .border_color(theme.border)
                            .child(right),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::FileKind;

    #[test]
    fn detects_file_kinds() {
        assert_eq!(FileKind::detect("/a/b.XLSX"), Some(FileKind::Excel));
        assert_eq!(FileKind::detect("x.ods"), Some(FileKind::Excel));
        assert_eq!(FileKind::detect("x.jsonl"), Some(FileKind::Json));
        assert_eq!(FileKind::detect("x.tsv"), Some(FileKind::Tsv));
        assert_eq!(FileKind::detect("x.csv"), Some(FileKind::Csv));
        assert_eq!(FileKind::detect("x.txt"), None);
        for k in FileKind::ALL {
            assert_eq!(FileKind::from_key(k.key()), Some(k));
        }
    }
}
