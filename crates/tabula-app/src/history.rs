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
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::{History, HistoryEntry};

enum WriteOp {
    Append(String),
    Rewrite(Vec<String>),
}

/// Every executed statement, newest last.
pub struct QueryHistory {
    history: History,
    writes: Option<mpsc::UnboundedSender<WriteOp>>,
}

impl QueryHistory {
    pub fn load(cx: &mut Context<Self>) -> Self {
        let history = History::load(&History::default_path());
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
                        tracing::warn!("query history: {e}");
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

    pub fn record(&mut self, entry: HistoryEntry, cx: &mut Context<Self>) {
        if let Some(line) = self.history.push(entry) {
            self.write(WriteOp::Append(line));
            self.history.note_appended();
        }
        if self.history.needs_compaction() {
            self.write(WriteOp::Rewrite(self.history.snapshot_lines()));
            self.history.mark_compacted();
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.history.clear();
        self.write(WriteOp::Rewrite(Vec::new()));
        cx.notify();
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        self.history.entries()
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
    /// Indices into the history entries, newest first.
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

    fn refilter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().to_string();
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let only = self
            .connection_id
            .as_deref()
            .filter(|_| self.only_connection);
        let entries = self.history.read(cx).entries();
        self.results = (0..entries.len())
            .rev()
            .filter(|&ix| {
                let e = &entries[ix];
                if only.is_some_and(|id| e.connection_id != id) {
                    return false;
                }
                let sql = e.sql.to_lowercase();
                let source = e.source.to_lowercase();
                words.iter().all(|w| sql.contains(w) || source.contains(w))
            })
            .collect();
        self.select((!self.results.is_empty()).then_some(0), window, cx);
    }

    fn select(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = ix;
        let sql = self
            .selected_entry(cx)
            .map(|e| e.sql.clone())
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
        self.history.read(cx).entries().get(ix)
    }

    fn insert_selected(&mut self, run: bool, cx: &mut Context<Self>) {
        if let Some(sql) = self.selected_entry(cx).map(|e| e.sql.clone()) {
            cx.emit(if run {
                HistoryEvent::Run(sql)
            } else {
                HistoryEvent::Insert(sql)
            });
        }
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
        let entries = self.history.read(cx).entries();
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
                                .child(entry.source.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family("monospace")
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.history.read(cx).entries().len();
        let error = self.selected_entry(cx).and_then(|e| e.error.clone());
        let has_selection = self.selected.is_some();
        let count = self.results.len();

        v_flex()
            .w_full()
            .h(px(560.))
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
                                .child(if total == 0 {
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
                    .h(px(150.))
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
                            .label("Clear history")
                            .disabled(total == 0)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let history = this.history.clone();
                                window.open_alert_dialog(cx, move |alert, _, _| {
                                    let history = history.clone();
                                    alert
                                        .ok_variant(ButtonVariant::Danger)
                                        .title("Clear query history?")
                                        .description("Every saved statement will be deleted.")
                                        .show_cancel(true)
                                        .ok_text("Clear")
                                        .on_ok(move |_, _, cx| {
                                            history.update(cx, |h, cx| h.clear(cx));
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
                                if let Some(sql) = this.selected_entry(cx).map(|e| e.sql.clone()) {
                                    cx.write_to_clipboard(ClipboardItem::new_string(sql));
                                }
                            })),
                    )
                    .child(
                        Button::new("insert-history")
                            .small()
                            .label("Insert into console")
                            .disabled(!has_selection)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.insert_selected(false, cx)),
                            ),
                    )
                    .child(
                        Button::new("run-history")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Insert & Run")
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, _, cx| this.insert_selected(true, cx))),
                    ),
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
