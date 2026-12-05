//! Query history: the app-wide model (persisted in the background, in
//! order) and the "Query History" dialog to search and reuse statements.

use std::ops::Range;

use chrono::{Local, TimeZone as _};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::{History, HistoryEntry};

enum WriteOp {
    Append(String),
    Rewrite(Vec<String>),
}

/// One persisted JSON Lines log, written in order by a background task.
struct Log {
    history: History,
    writes: Option<mpsc::UnboundedSender<WriteOp>>,
}

impl Log {
    fn load(path: &std::path::Path, cx: &mut Context<QueryHistory>) -> Self {
        let history = History::load(path);
        // One writer task keeps appends in order.
        let writes = history.path().map(|path| {
            let path = path.to_owned();
            let (tx, mut rx) = mpsc::unbounded::<WriteOp>();
            cx.background_spawn(async move {
                while let Some(op) = rx.next().await {
                    let result = match op {
                        WriteOp::Append(line) => History::append_line(&path, &line),
                        WriteOp::Rewrite(lines) => History::rewrite(&path, &lines),
                    };
                    if let Err(e) = result {
                        tracing::warn!("{}: {e}", path.display());
                    }
                }
            })
            .detach();
            tx
        });
        Self { history, writes }
    }

    fn write(&self, op: WriteOp) {
        if let Some(tx) = &self.writes {
            let _ = tx.unbounded_send(op);
        }
    }

    fn record(&mut self, entry: HistoryEntry) {
        if let Some(line) = self.history.push(entry) {
            self.write(WriteOp::Append(line));
            self.history.note_appended();
        }
        if self.history.needs_compaction() {
            self.write(WriteOp::Rewrite(self.history.snapshot_lines()));
            self.history.mark_compacted();
        }
    }

    fn clear(&mut self) {
        self.history.clear();
        self.write(WriteOp::Rewrite(Vec::new()));
    }
}

/// Every executed statement, and the change log of committed data changes
/// (with before/after rows and undo SQL); newest last.
pub struct QueryHistory {
    queries: Log,
    changes: Log,
}

impl QueryHistory {
    pub fn load(cx: &mut Context<Self>) -> Self {
        Self {
            queries: Log::load(&History::default_path(), cx),
            changes: Log::load(&History::changes_path(), cx),
        }
    }

    pub fn record(&mut self, entry: HistoryEntry, cx: &mut Context<Self>) {
        self.queries.record(entry);
        cx.notify();
    }

    /// Add committed changes to the change log.
    pub fn record_changes(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) {
        for entry in entries {
            self.changes.record(entry);
        }
        cx.notify();
    }

    fn clear(&mut self, changes: bool, cx: &mut Context<Self>) {
        if changes {
            self.changes.clear();
        } else {
            self.queries.clear();
        }
        cx.notify();
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        self.queries.history.entries()
    }

    pub fn changes(&self) -> &[HistoryEntry] {
        self.changes.history.entries()
    }
}

pub enum HistoryEvent {
    /// Put this SQL into the active console.
    Insert(String),
    /// Put it in and run it.
    Run(String),
}

/// Content of the "Query History" dialog.
pub struct HistoryPanel {
    history: Entity<QueryHistory>,
    search: Entity<InputState>,
    preview: Entity<EditorState>,
    /// Restrict to this saved connection, when set.
    connection_id: Option<String>,
    only_connection: bool,
    /// Show the change log instead of executed statements.
    changes_mode: bool,
    /// Indices into the shown entries, newest first.
    results: Vec<usize>,
    selected: Option<usize>,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<HistoryEvent> for HistoryPanel {}

impl HistoryPanel {
    pub fn new(history: Entity<QueryHistory>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx
            .new(|cx| InputState::new(window, cx).placeholder("Search statements or connections…"));
        let preview = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .soft_wrap(true)
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &search,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.refilter(window, cx),
                    InputEvent::PressEnter { .. } => this.insert_selected(false, cx),
                    _ => {}
                },
            ),
            cx.observe_in(&history, window, |this, _, window, cx| {
                this.refilter(window, cx)
            }),
        ];
        Self {
            history,
            search,
            preview,
            connection_id: None,
            only_connection: false,
            changes_mode: false,
            results: Vec::new(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Prepare for showing: fresh search, newest entry selected.
    pub fn show(
        &mut self,
        connection_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connection_id = connection_id.filter(|id| !id.is_empty());
        self.only_connection &= self.connection_id.is_some();
        self.search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        self.refilter(window, cx);
    }

    fn list<'a>(&self, cx: &'a App) -> &'a [HistoryEntry] {
        let history = self.history.read(cx);
        if self.changes_mode {
            history.changes()
        } else {
            history.entries()
        }
    }

    fn set_changes_mode(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.changes_mode = on;
        self.refilter(window, cx);
    }

    fn refilter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().to_string();
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let only = self
            .connection_id
            .as_deref()
            .filter(|_| self.only_connection);
        let entries = self.list(cx);
        self.results = (0..entries.len())
            .rev()
            .filter(|&ix| {
                let e = &entries[ix];
                if only.is_some_and(|id| e.connection_id != id) {
                    return false;
                }
                let sql = e.sql.to_lowercase();
                let source = e.source.to_lowercase();
                let table = e
                    .change
                    .as_ref()
                    .map(|c| c.table.to_lowercase())
                    .unwrap_or_default();
                words
                    .iter()
                    .all(|w| sql.contains(w) || source.contains(w) || table.contains(w))
            })
            .collect();
        self.select((!self.results.is_empty()).then_some(0), window, cx);
    }

    fn select(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = ix;
        let sql = self
            .selected_entry(cx)
            .map(|e| match &e.change {
                Some(_) => change_text(e),
                None => e.sql.clone(),
            })
            .unwrap_or_default();
        self.preview
            .update(cx, |p, cx| p.set_value(sql, window, cx));
        if let Some(ix) = ix {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Top);
        }
        cx.notify();
    }

    fn selected_entry<'a>(&self, cx: &'a App) -> Option<&'a HistoryEntry> {
        let ix = *self.results.get(self.selected?)?;
        self.list(cx).get(ix)
    }

    fn insert_selected(&mut self, run: bool, cx: &mut Context<Self>) {
        // The change log never runs anything directly: undo SQL must be
        // read (and run) from a console.
        if self.changes_mode {
            if let Some(undo) = self.selected_undo(cx) {
                cx.emit(HistoryEvent::Insert(undo));
            }
            return;
        }
        if let Some(sql) = self.selected_entry(cx).map(|e| e.sql.clone()) {
            cx.emit(if run {
                HistoryEvent::Run(sql)
            } else {
                HistoryEvent::Insert(sql)
            });
        }
    }

    /// Undo SQL of the selected change, with a header saying what it undoes.
    fn selected_undo(&self, cx: &App) -> Option<String> {
        let entry = self.selected_entry(cx)?;
        let change = entry.change.as_ref()?;
        let undo = change.undo.as_ref()?;
        Some(format!(
            "-- Undo of the change to {} made {} on {}.\n\
             -- Check that the rows have not changed since, then run it.\n{undo}\n",
            change.table,
            when_text(entry.at),
            entry.source
        ))
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            return;
        }
        let current = self.selected.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.results.len() as isize - 1);
        self.select(Some(next as usize), window, cx);
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let entries = self.list(cx);
        let today = Local::now().date_naive();
        range
            .filter_map(|row| {
                let entry = entries.get(*self.results.get(row)?)?;
                let selected = self.selected == Some(row);
                let when = Local
                    .timestamp_millis_opt(entry.at)
                    .single()
                    .map(|t| {
                        if t.date_naive() == today {
                            t.format("%H:%M:%S").to_string()
                        } else {
                            t.format("%Y-%m-%d %H:%M").to_string()
                        }
                    })
                    .unwrap_or_default();
                let (status, color) = match (&entry.error, entry.rows) {
                    _ if entry.change.is_some() => {
                        let c = entry.change.as_ref().expect("checked");
                        let undo = if c.undo.is_some() { "" } else { " · no undo" };
                        (
                            format!("{} row(s){undo}", c.rows.len()),
                            if c.undo.is_some() {
                                theme.muted_foreground
                            } else {
                                theme.warning
                            },
                        )
                    }
                    (Some(_), _) => ("error".to_string(), theme.danger),
                    (None, Some(rows)) => (format!("{rows} rows"), theme.muted_foreground),
                    (None, None) => ("ok".to_string(), theme.muted_foreground),
                };
                Some(
                    h_flex()
                        .id(("history-row", row))
                        .w_full()
                        .h(px(28.))
                        .px_2()
                        .gap_3()
                        .text_sm()
                        .cursor_pointer()
                        .when(selected, |this| this.bg(theme.accent))
                        .hover(|this| this.bg(theme.accent.opacity(0.5)))
                        .child(
                            div()
                                .w(px(118.))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(when),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .flex_shrink_0()
                                .text_xs()
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(match &entry.change {
                                    Some(c) => format!("{} · {}", entry.source, c.table),
                                    None => entry.source.clone(),
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .child(one_line(&entry.sql)),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .flex_shrink_0()
                                .text_xs()
                                .text_right()
                                .text_color(color)
                                .child(format!(
                                    "{status} · {}",
                                    crate::results::format_ms(entry.elapsed_ms)
                                )),
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.select(Some(row), window, cx);
                            if event.click_count() >= 2 {
                                this.insert_selected(false, cx);
                            }
                        }))
                        .into_any_element(),
                )
            })
            .collect()
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shrink with a small window so the dialog's buttons stay on screen.
        let height = (window.viewport_size().height - px(180.)).clamp(px(300.), px(560.));
        let total = self.list(cx).len();
        let changes_mode = self.changes_mode;
        let has_undo = self
            .selected_entry(cx)
            .is_some_and(|e| e.change.as_ref().is_some_and(|c| c.undo.is_some()));
        let error = self.selected_entry(cx).and_then(|e| e.error.clone());
        let has_selection = self.selected.is_some();
        let count = self.results.len();

        v_flex()
            .w_full()
            .h(height)
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "down" => this.move_selection(1, window, cx),
                    "up" => this.move_selection(-1, window, cx),
                    "pagedown" => this.move_selection(10, window, cx),
                    "pageup" => this.move_selection(-10, window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("history-queries")
                            .small()
                            .ghost()
                            .label("Queries")
                            .selected(!changes_mode)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_changes_mode(false, window, cx)
                            })),
                    )
                    .child(
                        Button::new("history-changes")
                            .small()
                            .ghost()
                            .label("Data changes")
                            .selected(changes_mode)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_changes_mode(true, window, cx)
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .min_w_0()
                            .truncate()
                            .child(if changes_mode {
                                "Committed changes with the old values and the SQL that restores them"
                            } else {
                                "Every statement that was run"
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search).small()))
                    .when(self.connection_id.is_some(), |this| {
                        this.child(
                            Checkbox::new("only-connection")
                                .small()
                                .label("This connection only")
                                .checked(self.only_connection)
                                .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                    this.only_connection = *checked;
                                    this.refilter(window, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{count} of {total}")),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .when(count == 0, |this| {
                        this.child(
                            div()
                                .p_3()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(if total == 0 && changes_mode {
                                    "No committed data changes yet. Grid saves and \
                                     INSERT / UPDATE / DELETE statements appear here once \
                                     they are committed."
                                } else if total == 0 {
                                    "No statements have been run yet."
                                } else {
                                    "Nothing matches."
                                }),
                        )
                    })
                    .child(
                        uniform_list(
                            "history-list",
                            count,
                            cx.processor(|this, range, _, cx| this.render_rows(range, cx)),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .h(px(if changes_mode { 240. } else { 150. }))
                    .flex_shrink_0()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .child(Editor::new(&self.preview).bordered(false).h_full()),
            )
            .when_some(error, |this, e| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .truncate()
                        .child(e),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("clear-history")
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .label(if changes_mode { "Clear change log" } else { "Clear history" })
                            .disabled(total == 0)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let history = this.history.clone();
                                window.open_alert_dialog(cx, move |alert, _, _| {
                                    let history = history.clone();
                                    alert
                                        .ok_variant(ButtonVariant::Danger)
                                        .title(if changes_mode {
                                            "Clear the change log?"
                                        } else {
                                            "Clear query history?"
                                        })
                                        .description(if changes_mode {
                                            "The recorded old values and undo SQL will be deleted; \
                                             changes made since cannot be traced or undone from here."
                                        } else {
                                            "Every saved statement will be deleted."
                                        })
                                        .show_cancel(true)
                                        .ok_text("Clear")
                                        .on_ok(move |_, _, cx| {
                                            history.update(cx, |h, cx| h.clear(changes_mode, cx));
                                            true
                                        })
                                });
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("copy-history")
                            .small()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.selected_entry(cx).map(|e| match &e.change {
                                    Some(_) => change_text(e),
                                    None => e.sql.clone(),
                                });
                                if let Some(sql) = text {
                                    cx.write_to_clipboard(ClipboardItem::new_string(sql));
                                }
                            })),
                    )
                    .when(changes_mode, |this| {
                        this.child(
                            Button::new("undo-change")
                                .small()
                                .primary()
                                .icon(IconName::Undo2)
                                .label("Open undo SQL in console")
                                .disabled(!has_undo)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.insert_selected(false, cx)),
                                ),
                        )
                    })
                    .when(!changes_mode, |this| {
                        this.child(
                            Button::new("insert-history")
                                .small()
                                .label("Insert into console")
                                .disabled(!has_selection)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.insert_selected(false, cx)),
                                ),
                        )
                    })
                    .when(!changes_mode, |this| this.child(
                        Button::new("run-history")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Insert & Run")
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, _, cx| this.insert_selected(true, cx))),
                    )),
            )
    }
}

fn one_line(sql: &str) -> String {
    let s = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 200 {
        format!("{}…", s.chars().take(200).collect::<String>())
    } else {
        s
    }
}

fn when_text(at: i64) -> String {
    Local
        .timestamp_millis_opt(at)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

/// Rows shown in the change preview; the rest are summarized.
const PREVIEW_ROWS: usize = 200;

/// Readable account of a change-log entry: what ran, the old and new
/// values, and the undo SQL.
fn change_text(entry: &HistoryEntry) -> String {
    let Some(change) = &entry.change else {
        return entry.sql.clone();
    };
    let cell = |v: &Option<String>| match v {
        None => "NULL".to_string(),
        Some(s) => format!("'{}'", one_line_value(s)),
    };
    let mut out = format!(
        "-- {} · {} · {}{} · {} row(s)\n-- Executed:\n{}\n\n-- Before → after:\n",
        when_text(entry.at),
        entry.source,
        change.table,
        change
            .database
            .as_ref()
            .map(|d| format!(" (database {d})"))
            .unwrap_or_default(),
        change.rows.len(),
        entry.sql.trim_end().trim_end_matches(';').to_owned() + ";"
    );
    for (i, row) in change.rows.iter().take(PREVIEW_ROWS).enumerate() {
        let line = match (&row.before, &row.after) {
            (Some(b), Some(a)) => {
                let diffs: Vec<String> = change
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(c, _)| b.get(*c) != a.get(*c))
                    .map(|(c, name)| format!("{name}: {} → {}", cell(&b[c]), cell(&a[c])))
                    .collect();
                format!("updated  {}", diffs.join(", "))
            }
            (Some(b), None) => format!("deleted  {}", columns_text(&change.columns, b, cell)),
            (None, Some(a)) => format!("inserted {}", columns_text(&change.columns, a, cell)),
            (None, None) => "(row not captured)".into(),
        };
        out.push_str(&format!("-- [{}] {line}\n", i + 1));
    }
    if change.rows.len() > PREVIEW_ROWS {
        out.push_str(&format!(
            "-- … {} more row(s) (Copy gives them all)\n",
            change.rows.len() - PREVIEW_ROWS
        ));
    }
    if let Some(note) = &change.note {
        out.push_str(&format!("\n-- {note}\n"));
    }
    if let Some(undo) = &change.undo {
        out.push_str("\n-- Undo (restores the old values):\n");
        out.push_str(undo);
        out.push('\n');
    }
    out
}

fn columns_text(
    columns: &[String],
    row: &[Option<String>],
    cell: impl Fn(&Option<String>) -> String,
) -> String {
    columns
        .iter()
        .zip(row)
        .map(|(name, v)| format!("{name} = {}", cell(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn one_line_value(s: &str) -> String {
    let flat = s.replace(['\n', '\r'], " ");
    if flat.chars().count() > 80 {
        format!("{}…", flat.chars().take(80).collect::<String>())
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::change_text;
    use tabula_config::{ChangeRecord, HistoryEntry, RowChange};

    #[test]
    fn change_text_shows_old_and_new_values_and_undo() {
        let entry = HistoryEntry {
            at: 0,
            connection_id: String::new(),
            source: "Prod".into(),
            sql: "UPDATE authors SET name = 'TEST' WHERE id = 1".into(),
            elapsed_ms: 1,
            rows: Some(1),
            error: None,
            change: Some(ChangeRecord {
                database: None,
                table: "public.authors".into(),
                columns: vec!["id".into(), "name".into()],
                rows: vec![
                    RowChange {
                        before: Some(vec![Some("1".into()), Some("An".into())]),
                        after: Some(vec![Some("1".into()), Some("TEST".into())]),
                    },
                    RowChange {
                        before: Some(vec![Some("2".into()), None]),
                        after: None,
                    },
                ],
                undo: Some("UPDATE x;".into()),
                note: None,
            }),
        };
        let text = change_text(&entry);
        assert!(
            text.contains("-- [1] updated  name: 'An' → 'TEST'"),
            "{text}"
        );
        assert!(
            text.contains("-- [2] deleted  id = '2', name = NULL"),
            "{text}"
        );
        assert!(text.contains("UPDATE authors SET name = 'TEST' WHERE id = 1;"));
        assert!(text.ends_with("-- Undo (restores the old values):\nUPDATE x;\n"));
    }
}
