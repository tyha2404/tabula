//! Full export tool tab: re-run a statement (a result's query, or a whole
//! table) on a dedicated session and stream every row straight into a file
//! through `tabula-export` — never through the grid — with progress, Cancel
//! and format options (delimiter, header, NULL text, gzip, SQL table name).

use crate::pick;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use tabula_core::Error;
use tabula_export::{Format, Options};
use tabula_transfer::{DriverSource, ExportSink, TransferOptions, run_transfer};

use super::endpoint::{Progress, Tracked, current_defaults};
use crate::connection_manager::Choice;
use crate::runtime;
use crate::tools::{ToolContext, ToolEvent};

/// Rows fetched and written per batch.
const BATCH: usize = 5000;

enum Status {
    Idle,
    Busy,
    Done(String),
    Error(String),
}

/// What to export when the tab opens.
pub struct ExportRequest {
    pub sql: String,
    pub database: Option<String>,
    /// Default table name for SQL formats / the file name.
    pub table: Option<String>,
}

pub struct ExportPanel {
    ctx: ToolContext,
    sql: Entity<EditorState>,
    database: Entity<InputState>,
    format: Entity<SelectState<Vec<Choice<Format>>>>,
    delimiter: Entity<InputState>,
    null_text: Entity<InputState>,
    table: Entity<InputState>,
    path: Entity<InputState>,
    header: bool,
    gzip: bool,
    status: Status,
    progress: Option<Progress>,
    started: Option<Instant>,
    elapsed: Option<Duration>,
    _task: Option<Task<()>>,
    _poll: Option<Task<()>>,
    _subscription: Subscription,
}

impl EventEmitter<ToolEvent> for ExportPanel {}

fn default_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `path` with the extension of `format` (keeping a `.gz` suffix choice).
fn with_extension(path: &str, format: Format, gzip: bool) -> String {
    let mut p = path.trim().to_string();
    if let Some(stripped) = p.strip_suffix(".gz") {
        p = stripped.to_string();
    }
    let pb = PathBuf::from(&p);
    let stem = pb
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".into());
    let mut out = pb
        .with_file_name(format!("{stem}.{}", format.extension()))
        .display()
        .to_string();
    if gzip && format != Format::Xlsx {
        out.push_str(".gz");
    }
    out
}

impl ExportPanel {
    pub fn new(
        ctx: ToolContext,
        request: ExportRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (db, _) = current_defaults(&ctx, cx);
        let input = |placeholder: &'static str,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let base = request
            .table
            .as_deref()
            .map(|t| t.rsplit('.').next().unwrap_or(t).to_owned())
            .unwrap_or_else(|| "export".into());
        let sql_text = request.sql.clone();
        let sql = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(true)
                .language("sql")
                .default_value(sql_text)
        });
        let database = input(
            "database (default)",
            request.database.or(db).unwrap_or_default(),
            window,
            cx,
        );
        let formats: Vec<Choice<Format>> = Format::FILES
            .into_iter()
            .chain([Format::SqlUpsert])
            .map(|f| Choice::new(f, f.to_string()))
            .collect();
        let format = cx.new(|cx| SelectState::new(formats, Some(IndexPath::new(0)), window, cx));
        let delimiter = input("delimiter", ",".into(), window, cx);
        let null_text = input("(empty)", String::new(), window, cx);
        let table = input(
            "table name (SQL formats)",
            request.table.unwrap_or_else(|| "my_table".into()),
            window,
            cx,
        );
        let path = input(
            "output file",
            default_dir()
                .join(format!("{base}.csv"))
                .display()
                .to_string(),
            window,
            cx,
        );
        let subscription = cx.subscribe_in(
            &format,
            window,
            |this, _, event: &SelectEvent<Vec<Choice<Format>>>, window, cx| {
                if let SelectEvent::Confirm(Some(f)) = event {
                    let f = *f;
                    if f == Format::Xlsx {
                        this.gzip = false;
                    }
                    this.update_extension(f, window, cx);
                }
            },
        );
        Self {
            ctx,
            sql,
            database,
            format,
            delimiter,
            null_text,
            table,
            path,
            header: true,
            gzip: false,
            status: Status::Idle,
            progress: None,
            started: None,
            elapsed: None,
            _task: None,
            _poll: None,
            _subscription: subscription,
        }
    }

    fn selected_format(&self, cx: &App) -> Format {
        self.format
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(Format::Csv)
    }

    fn update_extension(&mut self, format: Format, window: &mut Window, cx: &mut Context<Self>) {
        let path = with_extension(&self.path.read(cx).value(), format, self.gzip);
        self.path.update(cx, |i, cx| i.set_value(path, window, cx));
        cx.notify();
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy)
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self
            .sql
            .read(cx)
            .value()
            .trim()
            .trim_end_matches(';')
            .to_string();
        if sql.is_empty() {
            self.status = Status::Error("Enter the statement to export.".into());
            return cx.notify();
        }
        let path = PathBuf::from(self.path.read(cx).value().trim());
        if path.as_os_str().is_empty() {
            self.status = Status::Error("Enter the output file.".into());
            return cx.notify();
        }
        // A bare name goes to the downloads folder, not the working directory.
        let path = if path.is_relative() {
            default_dir().join(path)
        } else {
            path
        };
        let format = self.selected_format(cx);
        let delimiter = self.delimiter.read(cx).value().to_string();
        let delimiter = match delimiter.as_str() {
            "\\t" | "tab" => b'\t',
            d if d.len() == 1 => d.as_bytes()[0],
            _ => {
                self.status = Status::Error("The delimiter must be one character (or \\t).".into());
                return cx.notify();
            }
        };
        let table = self.table.read(cx).value().trim().to_string();
        let options = Options {
            table: if table.is_empty() {
                "my_table".into()
            } else {
                table
            },
            dialect: self.ctx.dialect(),
            header: self.header,
            rows_per_insert: 500,
            key_columns: Vec::new(),
            delimiter,
            null_text: self.null_text.read(cx).value().to_string(),
        };
        let gzip = self.gzip && format != Format::Xlsx;
        let database =
            Some(self.database.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let ctx = self.ctx.clone();
        let progress = Progress::default();
        self.progress = Some(progress.clone());
        self.status = Status::Busy;
        self.started = Some(Instant::now());
        self.elapsed = None;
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
        let target = path.clone();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = runtime::run(async move {
                let conn = ctx.open(database).await?;
                let mut options = options;
                if format == Format::SqlUpsert {
                    // Key columns: the primary key of the table named in
                    // the options, when it can be found.
                    let (schema, name) = match options.table.rsplit_once('.') {
                        Some((s, n)) => (s.to_string(), n.to_string()),
                        None => (String::new(), options.table.clone()),
                    };
                    let schema = if schema.is_empty() {
                        conn.current_schema()
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or_default()
                    } else {
                        schema
                    };
                    if let Some(t) =
                        tabula_introspect::introspect_table(&*conn, &schema, &name).await?
                    {
                        options.key_columns = tabula_meta::primary_key_columns(&t);
                    }
                }
                let mut source = Tracked {
                    inner: DriverSource::query(conn, sql, Vec::new()).with_fetch_size(BATCH),
                    progress,
                    pick: None,
                };
                let mut sink = ExportSink::new(&target, format, options, gzip);
                run_transfer(
                    &mut source,
                    &mut sink,
                    &TransferOptions {
                        batch_size: BATCH,
                        ..TransferOptions::default()
                    },
                )
                .await
            })
            .await;
            this.update(cx, |this, cx| {
                this.elapsed = this.started.map(|s| s.elapsed());
                this.status = match result {
                    Ok(stats) => Status::Done(format!(
                        "Exported {} row(s) to {} in {}.",
                        stats.rows_written,
                        path.display(),
                        crate::results::format_ms(this.elapsed.map_or(0, |d| d.as_millis() as u64))
                    )),
                    Err(Error::Cancelled) => Status::Error(format!(
                        "Cancelled after {} row(s); the partial file was removed.",
                        this.progress.as_ref().map_or(0, Progress::rows)
                    )),
                    Err(e) => Status::Error(format!("Export failed (no file written): {e}")),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = PathBuf::from(self.path.read(cx).value().trim());
        let dir = current
            .parent()
            .filter(|p| p.is_dir())
            .map(PathBuf::from)
            .unwrap_or_else(default_dir);
        let name = current
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        let picked = cx.prompt_for_new_path(&dir, name.as_deref());
        let input = self.path.clone();
        cx.spawn_in(window, async move |_, cx| {
            let message = match picked.await {
                Ok(Ok(Some(path))) => {
                    let text = path.display().to_string();
                    cx.update(|window, cx| {
                        input.update(cx, |i, cx| i.set_value(text, window, cx));
                    })
                    .ok();
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(e)) => format!("Cannot open the save dialog ({e}); type the path instead."),
                Err(_) => "Cannot open the save dialog; type the path instead.".into(),
            };
            cx.update(|window, cx| super::endpoint::notify(window, cx, message, true))
                .ok();
        })
        .detach();
    }
}

impl Render for ExportPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy();
        let format = self.selected_format(cx);
        let rows = self.progress.as_ref().map_or(0, Progress::rows);
        let (status, color) = match &self.status {
            Status::Idle => (
                "Every row of the statement is exported (re-run on a new session), streamed to the file."
                    .to_string(),
                theme.muted_foreground,
            ),
            Status::Busy => {
                let secs = self.started.map_or(0.0, |s| s.elapsed().as_secs_f64());
                let rate = if secs > 0.0 { rows as f64 / secs } else { 0.0 };
                (
                    format!("Exporting… {rows} row(s) written · {secs:.0} s · {rate:.0} rows/s"),
                    theme.muted_foreground,
                )
            }
            Status::Done(s) => (s.clone(), theme.success),
            Status::Error(s) => (s.clone(), theme.danger),
        };
        let label = |t: &'static str| div().text_sm().child(t);
        let delimited = matches!(format, Format::Csv | Format::Tsv);
        let sql_format = matches!(format, Format::SqlInsert | Format::SqlUpsert);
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
                            .child(div().w(px(70.)).text_sm().font_semibold().child("Source"))
                            .child(div().w(px(240.)).text_sm().truncate().child(format!(
                                "Current: {}",
                                self.ctx.source.display_name()
                            )))
                            .child(label("Database"))
                            .child(pick::field("exp-db-pick", &self.database, 150., "Pick a database", pick::databases(&self.ctx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(70.)).text_sm().font_semibold().child("Format"))
                            .child(div().w(px(150.)).child(Select::new(&self.format).small()))
                            .child(
                                Checkbox::new("exp-header").small()
                                    .label("Header")
                                    .checked(self.header)
                                    .disabled(!delimited && format != Format::Xlsx)
                                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                                        this.header = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(label("Delimiter"))
                            .child(div().w(px(72.)).child(if format == Format::Csv {
                                pick::input("exp-delim-pick", &self.delimiter, "Pick a delimiter", pick::labeled(pick::DELIMITERS))
                            } else {
                                Input::new(&self.delimiter).small().disabled(true)
                            }))
                            .child(label("NULL as"))
                            .child(div().w(px(100.)).child(if delimited {
                                pick::input("exp-null-pick", &self.null_text, "How NULL is written", pick::labeled(pick::NULL_TEXTS))
                            } else {
                                Input::new(&self.null_text).small().disabled(true)
                            }))
                            .child(
                                Checkbox::new("exp-gzip").small()
                                    .label("gzip (.gz)")
                                    .checked(self.gzip)
                                    .disabled(format == Format::Xlsx)
                                    .on_click(cx.listener(|this, v: &bool, window, cx| {
                                        this.gzip = *v;
                                        let f = this.selected_format(cx);
                                        this.update_extension(f, window, cx);
                                    })),
                            )
                            .child(label("SQL table"))
                            .child(
                                div()
                                    .w(px(150.))
                                    .child(Input::new(&self.table).small().disabled(!sql_format)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(70.)).text_sm().font_semibold().child("File"))
                            .child(div().w(px(520.)).child(Input::new(&self.path).small()))
                            .child(
                                Button::new("exp-browse")
                                    .small()
                                    .ghost()
                                    .label("Browse…")
                                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                            )
                            .child(
                                Button::new("exp-run")
                                    .small()
                                    .primary()
                                    .label("Export all rows")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                            )
                            .child(
                                Button::new("exp-cancel")
                                    .small()
                                    .label("Cancel")
                                    .disabled(!busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(p) = &this.progress {
                                            p.cancel();
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_sm().text_color(color).child(status))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if format == Format::Xlsx {
                            "Excel: written in constant-memory mode; a new sheet starts every 1,048,576 rows."
                        } else {
                            "Memory stays bounded: rows are fetched and written in batches of 5,000."
                        },
                    )),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .gap_1()
                    .child(div().text_sm().font_semibold().child("Statement"))
                    .child(div().flex_1().min_h_0().child(Editor::new(&self.sql).h_full())),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Format, with_extension};

    #[test]
    fn extension_follows_format_and_gzip() {
        assert_eq!(
            with_extension("/tmp/users.csv", Format::Json, false),
            "/tmp/users.json"
        );
        assert_eq!(
            with_extension("/tmp/users.csv", Format::Csv, true),
            "/tmp/users.csv.gz"
        );
        assert_eq!(
            with_extension("/tmp/users.csv.gz", Format::Xlsx, true),
            "/tmp/users.xlsx"
        );
        assert_eq!(
            with_extension("/tmp/users.csv.gz", Format::Tsv, false),
            "/tmp/users.tsv"
        );
    }
}
