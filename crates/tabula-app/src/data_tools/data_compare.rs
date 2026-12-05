//! Data Compare tool tab: stream two tables (possibly on different
//! connections) ordered by key, merge-join them and generate a sync script.
//!
//! Both sides are streamed (see [`tabula_compare::compare_streams`]), so
//! memory stays bounded whatever the table size: only differing rows are
//! kept, up to the detail cap; beyond it the differences are still counted.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_compare::{CompareProgress, DataDiff, DiffCounts, compare_streams, ordered_select};

use tabula_core::{Error, Row};
use tabula_meta::{Table, primary_key_columns, qual_name};

use super::endpoint::{EndpointPicker, Resolved, grid, save_text};
use super::logic::{changed_cells, parse_key_columns, sync_script};
use crate::runtime;
use crate::tools::{ToolContext, ToolEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    OnlySource,
    OnlyTarget,
    Different,
    Duplicates,
}

struct Outcome {
    columns: Vec<String>,
    /// The differing rows kept (at most the detail cap).
    diff: DataDiff,
    /// Totals over all rows.
    counts: DiffCounts,
    /// Some differences were counted but not kept.
    truncated: bool,
    key_names: Vec<String>,
    elapsed: Duration,
}

enum Status {
    Idle,
    Busy(String),
    Info(String),
    Error(String),
}

pub struct DataComparePanel {
    source: EndpointPicker,
    target: EndpointPicker,
    keys: Entity<InputState>,
    cap: Entity<InputState>,
    file: Entity<InputState>,
    script: Entity<EditorState>,
    outcome: Option<Outcome>,
    view: View,
    status: Status,
    progress: Option<Arc<CompareProgress>>,
    started: Option<Instant>,
    _task: Option<Task<()>>,
    _poll: Option<Task<()>>,
}

impl EventEmitter<ToolEvent> for DataComparePanel {}

impl DataComparePanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = EndpointPicker::new("dc-src", ctx.clone(), true, false, window, cx);
        let target = EndpointPicker::new("dc-tgt", ctx, true, false, window, cx);
        let field = |placeholder: &'static str,
                     value: &str,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value.to_owned())
            })
        };
        let keys = field("key columns (default: primary key)", "", window, cx);
        let cap = field("detail cap", "100000", window, cx);
        let file = field("File (optional: else a save dialog)", "", window, cx);
        let script = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .soft_wrap(false)
                .language("sql")
        });
        Self {
            source,
            target,
            keys,
            cap,
            file,
            script,
            outcome: None,
            view: View::Different,
            status: Status::Idle,
            progress: None,
            started: None,
            _task: None,
            _poll: None,
        }
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &self.progress {
            p.cancel();
        }
        cx.notify();
    }

    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let resolved = (self.source.resolve(cx), self.target.resolve(cx));
        let (src, tgt) = match resolved {
            (
                Ok(Resolved::Connection {
                    endpoint: se,
                    database: sd,
                    schema: ss,
                    table: st,
                }),
                Ok(Resolved::Connection {
                    endpoint: te,
                    database: td,
                    schema: ts,
                    table: tt,
                }),
            ) => ((se, sd, ss, st), (te, td, ts, tt)),
            (Err(e), _) | (_, Err(e)) => return self.fail(e, cx),
            _ => return self.fail("Snapshots cannot be data-compared.".into(), cx),
        };
        if src.3.is_empty() || tgt.3.is_empty() {
            return self.fail("Enter both table names.".into(), cx);
        }
        let cap: usize = match self.cap.read(cx).value().trim().parse() {
            Ok(n) if n > 0 => n,
            _ => return self.fail("The detail cap must be a positive number.".into(), cx),
        };
        let keys_text = self.keys.read(cx).value().to_string();
        let target_dialect = tgt.0.dialect();
        let source_dialect = src.0.dialect();
        let progress = Arc::new(CompareProgress::default());
        self.progress = Some(progress.clone());
        self.outcome = None;
        self.started = Some(Instant::now());
        self.status = Status::Busy("Comparing…".into());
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
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            let result = runtime::run(async move {
                let (se, sd, ss, st) = src;
                let (te, td, ts, tt) = tgt;
                let s_conn = se.open(sd).await?;
                let t_conn = te.open(td).await?;
                let s_table = tabula_introspect::introspect_table(&*s_conn.conn, &ss, &st)
                    .await?
                    .ok_or_else(|| Error::Config(format!("source table {ss}.{st} not found")))?;
                let t_table = tabula_introspect::introspect_table(&*t_conn.conn, &ts, &tt)
                    .await?
                    .ok_or_else(|| Error::Config(format!("target table {ts}.{tt} not found")))?;
                let columns: Vec<String> = s_table
                    .columns
                    .iter()
                    .filter(|c| t_table.columns.iter().any(|t| t.name == c.name))
                    .map(|c| c.name.clone())
                    .collect();
                if columns.is_empty() {
                    return Err(Error::Config("the tables share no column names".into()));
                }
                let key_idx = if keys_text.trim().is_empty() {
                    let pk = primary_key_columns(&s_table);
                    if pk.is_empty() {
                        return Err(Error::Config(
                            "the source table has no primary key: enter key columns".into(),
                        ));
                    }
                    parse_key_columns(&pk.join(","), &columns).map_err(Error::Config)?
                } else {
                    parse_key_columns(&keys_text, &columns).map_err(Error::Config)?
                };
                let key_names: Vec<String> = key_idx.iter().map(|&i| columns[i].clone()).collect();
                let s_sql = ordered_select(
                    source_dialect,
                    Some(&ss),
                    &st,
                    &columns,
                    &key_types(&s_table, &key_names),
                );
                let t_sql = ordered_select(
                    target_dialect,
                    Some(&ts),
                    &tt,
                    &columns,
                    &key_types(&t_table, &key_names),
                );
                let (diff, counts, truncated) = compare_streams(
                    s_conn.conn.clone(),
                    &s_sql,
                    t_conn.conn.clone(),
                    &t_sql,
                    key_idx.clone(),
                    cap,
                    &progress,
                )
                .await?;
                let table = qual_name(target_dialect, Some(&ts), &tt);
                let mut script = String::new();
                if truncated {
                    script.push_str(&format!(
                        "-- WARNING: {} difference(s) found but only the first {} row(s) were kept \
                         (detail cap): this script is partial. Apply it and compare again, or raise \
                         the cap.\n",
                        counts.differences(),
                        cap
                    ));
                }
                script.push_str(&sync_script(target_dialect, &table, &columns, &key_idx, &diff));
                Ok((
                    Outcome {
                        columns,
                        diff,
                        counts,
                        truncated,
                        key_names,
                        elapsed: started.elapsed(),
                    },
                    script,
                ))
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((outcome, script)) => {
                    let c = &outcome.counts;
                    this.status = Status::Info(format!(
                        "{} equal · {} only in source · {} only in target · {} different · {} duplicate key(s) — {:.1} s{}",
                        c.equal,
                        c.only_in_source,
                        c.only_in_target,
                        c.different,
                        c.duplicates,
                        outcome.elapsed.as_secs_f64(),
                        if outcome.truncated { " — detail cap reached: the grids and script are partial" } else { "" }
                    ));
                    let d = &outcome.diff;
                    this.view = if !d.different.is_empty() {
                        View::Different
                    } else if !d.only_in_source.is_empty() {
                        View::OnlySource
                    } else if !d.only_in_target.is_empty() {
                        View::OnlyTarget
                    } else if !d.duplicates.is_empty() {
                        View::Duplicates
                    } else {
                        View::Different
                    };
                    this.outcome = Some(outcome);
                    this.script.update(cx, |e, cx| e.set_value(script, window, cx));
                    cx.notify();
                }
                Err(Error::Cancelled) => this.fail("Cancelled.".into(), cx),
                Err(e) => this.fail(e.to_string(), cx),
            })
            .ok();
        }));
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.status = Status::Error(message);
        cx.notify();
    }

    fn file_path(&self, cx: &App) -> Option<PathBuf> {
        let text = self.file.read(cx).value().trim().to_string();
        (!text.is_empty()).then(|| PathBuf::from(text))
    }

    fn render_grid(&self, cx: &App) -> AnyElement {
        let Some(o) = &self.outcome else {
            return div().into_any_element();
        };
        let none = Vec::new();
        let rows: Vec<(Option<&'static str>, &Row, Vec<bool>)> = match self.view {
            View::OnlySource => o
                .diff
                .only_in_source
                .iter()
                .map(|r| (None, r, none.clone()))
                .collect(),
            View::OnlyTarget => o
                .diff
                .only_in_target
                .iter()
                .map(|r| (None, r, none.clone()))
                .collect(),
            View::Different => o
                .diff
                .different
                .iter()
                .flat_map(|(s, t)| {
                    let marks = changed_cells(s, t);
                    [(Some("src"), s, marks.clone()), (Some("tgt"), t, marks)]
                })
                .collect(),
            View::Duplicates => o
                .diff
                .duplicates
                .iter()
                .flat_map(|d| {
                    d.source_rows
                        .iter()
                        .map(|r| (Some("src"), r, Vec::new()))
                        .chain(d.target_rows.iter().map(|r| (Some("tgt"), r, Vec::new())))
                })
                .collect(),
        };
        grid("dc-grid", &o.columns, &rows, cx).into_any_element()
    }
}

/// `(column, declared type)` of each key column of `table`.
fn key_types(table: &Table, keys: &[String]) -> Vec<(String, String)> {
    keys.iter()
        .map(|k| {
            let ty = table
                .columns
                .iter()
                .find(|c| &c.name == k)
                .map(|c| c.type_name.clone())
                .unwrap_or_default();
            (k.clone(), ty)
        })
        .collect()
}

impl Render for DataComparePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy();
        let (status, color) = match &self.status {
            Status::Idle => (
                "Pick the two tables; rows are matched by key. The script makes the target equal to the source."
                    .to_string(),
                theme.muted_foreground,
            ),
            Status::Busy(s) => (
                match (&self.progress, self.started) {
                    (Some(p), Some(t)) => {
                        use std::sync::atomic::Ordering::Relaxed;
                        format!(
                            "{s} {} source / {} target row(s) read · {} difference(s) · {:.0} s",
                            p.source_rows.load(Relaxed),
                            p.target_rows.load(Relaxed),
                            p.different.load(Relaxed),
                            t.elapsed().as_secs_f64()
                        )
                    }
                    _ => s.clone(),
                },
                theme.muted_foreground,
            ),
            Status::Info(s) => (s.clone(), theme.success),
            Status::Error(s) => (s.clone(), theme.danger),
        };
        let counts = self.outcome.as_ref().map(|o| {
            (
                o.counts.only_in_source,
                o.counts.only_in_target,
                o.counts.different,
                o.counts.duplicates,
            )
        });
        let info = self.outcome.as_ref().map(|o| {
            let kept = o.diff.only_in_source.len()
                + o.diff.only_in_target.len()
                + o.diff.different.len() * 2
                + o.diff
                    .duplicates
                    .iter()
                    .map(|d| d.source_rows.len() + d.target_rows.len())
                    .sum::<usize>();
            format!(
                "Read {} source / {} target rows · key: {}{}",
                o.counts.source_rows,
                o.counts.target_rows,
                o.key_names.join(", "),
                if o.truncated {
                    format!(" · kept {kept} differing row(s) (detail cap)")
                } else {
                    String::new()
                }
            )
        });
        let tab =
            |id: &'static str, label: String, view: View, this: &Self, cx: &mut Context<Self>| {
                let active = this.view == view;
                Button::new(id)
                    .small()
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.ghost())
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.view = view;
                        cx.notify();
                    }))
            };
        let tabs = counts.map(|(s, t, d, u)| {
            h_flex()
                .gap_1()
                .child(tab(
                    "dc-tab-src",
                    format!("Only in source ({s})"),
                    View::OnlySource,
                    self,
                    cx,
                ))
                .child(tab(
                    "dc-tab-tgt",
                    format!("Only in target ({t})"),
                    View::OnlyTarget,
                    self,
                    cx,
                ))
                .child(tab(
                    "dc-tab-diff",
                    format!("Different ({d})"),
                    View::Different,
                    self,
                    cx,
                ))
                .child(tab(
                    "dc-tab-dup",
                    format!("Duplicate keys ({u})"),
                    View::Duplicates,
                    self,
                    cx,
                ))
        });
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
                            .child(div().w(px(56.)))
                            .child(div().w(px(240.)).child(Input::new(&self.keys).small()))
                            .child(div().text_sm().child("Detail cap"))
                            .child(crate::pick::field(
                                "dc-cap-pick",
                                &self.cap,
                                90.,
                                "Most differing rows listed in detail",
                                crate::pick::fixed(&["1000", "10000", "100000", "1000000"]),
                            ))
                            .child(
                                Button::new("dc-compare")
                                    .small()
                                    .primary()
                                    .label("Compare")
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.compare(window, cx)),
                                    ),
                            )
                            .child(
                                Button::new("dc-cancel")
                                    .small()
                                    .label("Cancel")
                                    .disabled(!busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                            ),
                    )
                    .child(div().text_sm().text_color(color).child(status))
                    .when_some(info, |this, i| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(i))
                    }),
            )
            .when_some(tabs, |this, tabs| {
                this.child(div().px_3().py_1().child(tabs))
            })
            .child(div().flex_1().min_h_0().px_2().child(self.render_grid(cx)))
            .child(
                v_flex()
                    .h(px(220.))
                    .flex_none()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("Sync script (target dialect)"),
                            )
                            .child(div().flex_1())
                            .child(div().w(px(260.)).child(Input::new(&self.file).small()))
                            .child(
                                Button::new("dc-save")
                                    .small()
                                    .label("Save script…")
                                    .disabled(self.outcome.is_none())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let text = this.script.read(cx).value().to_string();
                                        save_text(this.file_path(cx), "sync.sql", text, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("dc-console")
                                    .small()
                                    .label("Open in console")
                                    .disabled(self.outcome.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let sql = this.script.read(cx).value().to_string();
                                        cx.emit(ToolEvent::OpenInConsole {
                                            title: Some("Data sync".into()),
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
                            .child(Editor::new(&self.script).h_full()),
                    ),
            )
    }
}
