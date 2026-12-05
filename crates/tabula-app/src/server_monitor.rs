//! Server Monitor tool tab: lists active sessions / queries via
//! `tabula_drivers::admin` and allows cancelling queries or killing
//! connections.

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::component::notification::Notification;
use tabula_core::{Connection, DriverKind, QueryEvent, Value};
use tabula_drivers::admin::{
    BlockingRow, ProcessInfo, blocking_pairs_sql, blocking_tree, build_backup_command,
    kill_connection_sql, kill_query_sql, list_processes_sql, parse_process_id,
};

use crate::tools::{ToolContext, ToolEvent};

pub struct ServerMonitorPanel {
    ctx: ToolContext,
    processes: Vec<ProcessInfo>,
    /// `processes` ordered as a blocking tree.
    tree: Vec<BlockingRow>,
    /// Show only sessions that block or wait.
    only_blocking: bool,
    /// Why lock waits cannot be shown (missing privileges), if so.
    blocking_note: Option<String>,
    loading: bool,
    error: Option<String>,
    /// Session reused for listing and killing (opened on first use).
    session: Option<Arc<dyn Connection>>,
    /// Refresh every few seconds while on.
    auto_refresh: bool,
    _auto: Option<Task<()>>,
    _task: Option<Task<()>>,
}

const AUTO_REFRESH: Duration = Duration::from_secs(3);

impl EventEmitter<ToolEvent> for ServerMonitorPanel {}

impl ServerMonitorPanel {
    pub fn new(ctx: ToolContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            ctx,
            processes: Vec::new(),
            tree: Vec::new(),
            only_blocking: false,
            blocking_note: None,
            loading: false,
            error: None,
            session: None,
            auto_refresh: false,
            _auto: None,
            _task: None,
        };
        this.refresh(window, cx);
        this
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.error = None;
        cx.notify();

        let ctx = self.ctx.clone();
        let kind = ctx.kind();
        let sql = list_processes_sql(kind);
        let session = self.session.clone();

        let task = crate::runtime::run(async move {
            let conn = match session {
                Some(c) => c,
                None => ctx.open(None).await?,
            };
            let mut stream = conn.execute(sql, 200).await?;
            let mut cols: Vec<String> = Vec::new();
            let mut rows_out = Vec::new();
            while let Some(ev) = stream.next().await {
                match ev? {
                    QueryEvent::Columns(c) => {
                        cols = c
                            .into_iter()
                            .map(|col| col.name.to_ascii_lowercase())
                            .collect();
                    }
                    QueryEvent::Rows(batch) => {
                        for row in batch {
                            rows_out.push(row_to_process(&cols, &row, kind));
                        }
                    }
                    QueryEvent::Done { .. } => {}
                }
            }
            // Who waits for whom. Optional: it needs `sys` / privileges on
            // MySQL, so a failure just means no tree.
            let mut pairs = Vec::new();
            let mut note = None;
            if let Some(sql) = blocking_pairs_sql(kind) {
                match collect_pairs(conn.as_ref(), sql).await {
                    Ok(p) => pairs = p,
                    Err(e) => {
                        tracing::info!("blocking pairs: {e}");
                        note = Some(
                            "Lock waits cannot be shown, and without the PROCESS privilege only \
                             this user's own sessions are listed: grant PROCESS and SELECT on the \
                             sys / performance_schema lock views to see every session."
                                .to_owned(),
                        );
                    }
                }
            }
            Ok((conn, rows_out, pairs, note))
        });

        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, _, cx| {
                this.loading = false;
                this._task = None;
                match result {
                    Ok((conn, list, pairs, note)) => {
                        this.session = Some(conn);
                        this.blocking_note = note;
                        this.tree = blocking_tree(&list, &pairs);
                        this.processes = list;
                        this.error = None;
                    }
                    Err(e) => {
                        this.session = None; // reconnect next time
                        this.error = Some(e.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Ask before cancelling a query or killing a session.
    fn confirm_kill(
        &mut self,
        what: &'static str,
        process: &ProcessInfo,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        let detail = format!(
            "{} — session {} ({}{}).\n\n{}\n\nSQL: {sql}",
            what,
            process.id,
            process.user,
            process
                .db
                .as_deref()
                .map(|d| format!(" @ {d}"))
                .unwrap_or_default(),
            process.info.chars().take(200).collect::<String>(),
        );
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            let sql = sql.clone();
            alert
                .ok_variant(ButtonVariant::Danger)
                .title(format!("{what}?"))
                .description(detail.clone())
                .show_cancel(true)
                .ok_text(what)
                .on_ok(move |_, window, cx| {
                    let sql = sql.clone();
                    this.update(cx, |p, cx| p.run_kill(sql, window, cx)).ok();
                    true
                })
        });
    }

    fn set_auto_refresh(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.auto_refresh = on;
        self._auto = on.then(|| {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(AUTO_REFRESH).await;
                    let alive = this
                        .update_in(cx, |this, window, cx| this.refresh(window, cx))
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            })
        });
        cx.notify();
    }

    /// Dump the database with the server's own tool (pg_dump / mysqldump /
    /// sqlite3) into a file the user picks.
    fn backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config: tabula_core::ConnectionConfig = (*self.ctx.source).clone();
        if config.ssh.is_some() {
            window.push_notification(
                Notification::warning("Backup through an SSH tunnel is not supported yet."),
                cx,
            );
            return;
        }
        let base = config.database.clone().unwrap_or_else(|| "backup".into());
        let base = std::path::Path::new(&base)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(base);
        let dir = dirs::home_dir().unwrap_or_else(|| ".".into());
        let picked = cx.prompt_for_new_path(&dir, Some(&format!("{base}.sql")));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let target = path.display().to_string();
            let result = crate::runtime::blocking(move || -> Result<(), String> {
                let cmd = build_backup_command(&config, &target).map_err(|e| e.to_string())?;
                let out = std::process::Command::new(cmd.program)
                    .args(&cmd.args)
                    .envs(cmd.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .output()
                    .map_err(|e| format!("cannot run {} (is it installed?): {e}", cmd.program))?;
                if !out.status.success() {
                    return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
                }
                // pg_dump / mysqldump write to stdout; sqlite3 writes the file itself.
                if !out.stdout.is_empty() {
                    std::fs::write(&target, &out.stdout).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .await;
            let note = match result {
                Ok(Ok(())) => {
                    Notification::success(format!("Backup written to {}", path.display()))
                }
                Ok(Err(e)) => Notification::error(format!("Backup failed: {e}")),
                Err(e) => Notification::error(format!("Backup failed: {e}")),
            };
            cx.update(|window, cx| window.push_notification(note, cx))
                .ok();
        })
        .detach();
    }

    fn run_kill(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        let session = self.session.clone();
        let task = crate::runtime::run(async move {
            let conn = match session {
                Some(c) => c,
                None => ctx.open(None).await?,
            };
            let mut stream = conn.execute(&sql, 10).await?;
            while let Some(ev) = stream.next().await {
                ev?;
            }
            Ok(())
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| {
                this._task = None;
                match res {
                    Ok(()) => this.refresh(window, cx),
                    Err(e) => {
                        this.error = Some(e.to_string());
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
    }
}

fn val_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn row_to_process(cols: &[String], row: &[Value], kind: DriverKind) -> ProcessInfo {
    let col = |names: &[&str]| -> String {
        for name in names {
            if let Some(ix) = cols.iter().position(|c| c == name)
                && let Some(v) = row.get(ix)
            {
                return val_str(v);
            }
        }
        String::new()
    };
    if kind == DriverKind::Sqlite {
        return ProcessInfo {
            id: col(&["seq"]),
            user: "local".into(),
            host: "file".into(),
            db: Some(col(&["name"])).filter(|s| !s.is_empty()),
            state: "attached".into(),
            time_sec: 0,
            info: col(&["file"]),
        };
    }
    let time_sec = col(&["time_sec", "time"]).parse::<u64>().unwrap_or(0);
    let db = col(&["db"]);
    ProcessInfo {
        id: col(&["id"]),
        user: col(&["user"]),
        host: col(&["host"]),
        db: (!db.is_empty()).then_some(db),
        state: col(&["state", "command"]),
        time_sec,
        info: col(&["info"]),
    }
}

/// Rows of a two-column `(waiting, blocking)` query.
async fn collect_pairs(
    conn: &dyn Connection,
    sql: &str,
) -> tabula_core::Result<Vec<(String, String)>> {
    let mut stream = conn.execute(sql, 500).await?;
    let mut out = Vec::new();
    while let Some(ev) = stream.next().await {
        if let QueryEvent::Rows(rows) = ev? {
            for row in rows {
                if let [w, b, ..] = row.as_slice()
                    && !matches!(w, Value::Null)
                    && !matches!(b, Value::Null)
                {
                    out.push((w.display().trim().to_owned(), b.display().trim().to_owned()));
                }
            }
        }
    }
    Ok(out)
}

impl Render for ServerMonitorPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let kind = self.ctx.kind();
        let can_kill = kind != DriverKind::Sqlite;
        let count = self.processes.len();
        let waiting = self
            .tree
            .iter()
            .filter(|r| !r.blocked_by.is_empty())
            .count();
        let only_blocking = self.only_blocking;
        let rows: Vec<BlockingRow> = self
            .tree
            .iter()
            .filter(|r| !only_blocking || r.blocking_count > 0 || !r.blocked_by.is_empty())
            .cloned()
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
                    .child(div().text_sm().font_semibold().child("Server Monitor"))
                    .child(
                        Button::new("mon-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label(if self.loading {
                                "Loading…"
                            } else {
                                "Refresh"
                            })
                            .disabled(self.loading)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh(window, cx);
                            })),
                    )
                    .child(
                        Button::new("mon-auto")
                            .small()
                            .ghost()
                            .label("Auto refresh")
                            .selected(self.auto_refresh)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let on = !this.auto_refresh;
                                this.set_auto_refresh(on, window, cx);
                            })),
                    )
                    .child(
                        Button::new("mon-blocking")
                            .small()
                            .ghost()
                            .label("Blocking only")
                            .selected(only_blocking)
                            .tooltip("Show only sessions that hold up others or wait on a lock")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.only_blocking = !this.only_blocking;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if waiting > 0 {
                                theme.danger
                            } else {
                                theme.muted_foreground
                            })
                            .child(if waiting > 0 {
                                format!("{count} sessions · {waiting} waiting on locks")
                            } else {
                                format!("{count} sessions")
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("mon-backup")
                            .small()
                            .ghost()
                            .icon(IconName::Download)
                            .label("Backup…")
                            .tooltip("Dump with pg_dump / mysqldump / sqlite3 (external tools)")
                            .on_click(cx.listener(|this, _, window, cx| this.backup(window, cx))),
                    ),
            )
            .when_some(self.blocking_note.clone(), |this, note| {
                this.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(note),
                )
            })
            .when_some(self.error.clone(), |this, err| {
                this.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.title_bar)
                    .text_xs()
                    .font_semibold()
                    .child(div().w(px(70.)).child("ID"))
                    .child(div().w(px(100.)).child("User"))
                    .child(div().w(px(110.)).child("Database"))
                    .child(div().w(px(90.)).child("State"))
                    .child(div().w(px(60.)).child("Time (s)"))
                    .child(div().flex_1().child("Query / Info"))
                    .when(can_kill, |this| {
                        this.child(div().w(px(140.)).child("Actions"))
                    }),
            )
            .child(
                div()
                    .id("monitor-rows")
                    .flex_1()
                    .overflow_scroll()
                    .when(rows.is_empty() && !self.loading, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if only_blocking {
                                    "No session is blocking another one."
                                } else {
                                    "No other sessions."
                                }),
                        )
                    })
                    .children(rows.iter().map(|r| {
                        let ix = r.index;
                        let p = &self.processes[ix];
                        let pid = parse_process_id(&p.id).ok();
                        let (p_cancel, p_kill) = (p.clone(), p.clone());
                        let cancel_sql = pid.and_then(|id| kill_query_sql(kind, id));
                        let kill_sql = pid.and_then(|id| kill_connection_sql(kind, id));
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .border_b_1()
                            .border_color(theme.border)
                            .text_xs()
                            .items_center()
                            .when(r.blocking_count > 0, |row| {
                                row.bg(theme.danger.opacity(0.08))
                            })
                            .child(
                                h_flex()
                                    .w(px(70.))
                                    .pl(px(10. * r.depth.min(6) as f32))
                                    .child(div().truncate().child(if r.depth > 0 {
                                        format!("└ {}", p.id)
                                    } else {
                                        p.id.clone()
                                    })),
                            )
                            .child(div().w(px(100.)).truncate().child(p.user.clone()))
                            .child(
                                div()
                                    .w(px(110.))
                                    .truncate()
                                    .child(p.db.clone().unwrap_or_default()),
                            )
                            .child(div().w(px(90.)).truncate().child(p.state.clone()))
                            .child(div().w(px(60.)).child(p.time_sec.to_string()))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .when(r.blocking_count > 0, |row| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(theme.danger)
                                                .text_color(theme.background)
                                                .child(format!("blocks {}", r.blocking_count)),
                                        )
                                    })
                                    .when(!r.blocked_by.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded_sm()
                                                .border_1()
                                                .border_color(theme.warning)
                                                .text_color(theme.warning)
                                                .child(format!(
                                                    "waits for {}",
                                                    r.blocked_by.join(", ")
                                                )),
                                        )
                                    })
                                    .child(
                                        div()
                                            .min_w_0()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .truncate()
                                            .child(
                                                p.info
                                                    .split_whitespace()
                                                    .collect::<Vec<_>>()
                                                    .join(" "),
                                            ),
                                    ),
                            )
                            .when(can_kill, |this| {
                                this.child(
                                    h_flex()
                                        .w(px(140.))
                                        .gap_1()
                                        .when_some(cancel_sql, |row, sql| {
                                            row.child(
                                                Button::new(("cancel-q", ix))
                                                    .small()
                                                    .ghost()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.confirm_kill(
                                                                "Cancel query",
                                                                &p_cancel,
                                                                sql.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        })
                                        .when_some(kill_sql, |row, sql| {
                                            row.child(
                                                Button::new(("kill-c", ix))
                                                    .small()
                                                    .ghost()
                                                    .label("Kill")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.confirm_kill(
                                                                "Kill session",
                                                                &p_kill,
                                                                sql.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        }),
                                )
                            })
                    })),
            )
    }
}
