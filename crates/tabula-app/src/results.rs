//! Bottom panel of a console: an "Output" log of every statement run, and
//! one result grid per statement that returned rows — with filter, sort,
//! copy, export and a value viewer.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::table::{
    Column as TableColumn, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection,
    TableState,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::{Column, Error, QueryEvent, Row, Value};
use tabula_export::{Format, Options};
use tabula_sql::Dialect;

use crate::column_filter::ColumnFilterEditor;
use crate::edit::{Change, ChangeKind, EditTarget, PendingEdits, Resolve, edit_text};
use crate::grid::{ColumnFilter, FilterOp, ResultData};
use crate::metadata::{MetaStatus, Metadata};
use crate::{CancelCellEdit, CopySelection, EditCell, SubmitEdits};

/// Grids kept per run; later result sets are summarized in the log only.
const MAX_RESULT_SETS: usize = 30;

// ----- grid delegate ----------------------------------------------------------

/// What a grid action applies to.
#[derive(Clone, Copy)]
enum Target {
    /// The selected cell, row or column.
    Selection,
    /// One row (from the context menu).
    Row(usize),
    /// Every visible row.
    All,
}

pub struct ResultDelegate {
    pub(crate) data: ResultData,
    widths: Vec<Pixels>,
    panel: WeakEntity<ResultsPanel>,
    set_ix: usize,
    /// Changes staged on this result, shown until submitted or reverted.
    pending: PendingEdits,
    /// Cell being edited (row, column).
    editing: Option<(RowRef, usize)>,
    /// The cell editor has received focus (a blur before that is not the
    /// user leaving the cell).
    edit_focused: bool,
    cell_input: Entity<InputState>,
    editable: bool,
    filter_editor: Entity<ColumnFilterEditor>,
    /// Column whose filter popup is open.
    pub(crate) filter_open: Option<usize>,
}

/// A visible grid row: a fetched row (by data index) or a new one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowRef {
    Data(usize),
    New(usize),
}

impl ResultDelegate {
    fn row_ref(&self, view_row: usize) -> RowRef {
        let fetched = self.data.visible_len();
        if view_row < fetched {
            RowRef::Data(self.data.data_index(view_row))
        } else {
            RowRef::New(view_row - fetched)
        }
    }

    /// Text of a cell as currently staged (the editor's starting text).
    fn current_text(&self, view_row: usize, col: usize) -> String {
        match self.row_ref(view_row) {
            RowRef::Data(ix) => match self.pending.cell(ix, col) {
                Some(v) => v.clone().unwrap_or_default(),
                None => edit_text(&self.data.data_row(ix)[col]),
            },
            RowRef::New(i) => self
                .pending
                .inserts
                .get(i)
                .and_then(|r| r[col].clone())
                .flatten()
                .unwrap_or_default(),
        }
    }
}

impl TableDelegate for ResultDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.data.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.data.visible_len() + self.pending.inserts.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> TableColumn {
        let col = &self.data.columns[col_ix];
        TableColumn::new(format!("c{col_ix}"), col.name.clone())
            .width(self.widths.get(col_ix).copied().unwrap_or(px(120.)))
            .sortable()
            // Cells pad themselves, so their highlight fills the whole cell.
            .p_0()
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        self.data.set_sort(match sort {
            ColumnSort::Ascending => Some((col_ix, false)),
            ColumnSort::Descending => Some((col_ix, true)),
            ColumnSort::Default => None,
        });
        cx.notify();
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let col = &self.data.columns[col_ix];
        let active = self.data.column_filter(col_ix).is_some();
        let theme = cx.theme();
        // `primary` is near white/black in the default themes: use the
        // accent blue so an active filter stands out.
        let funnel_color = if active {
            theme.info
        } else {
            theme.muted_foreground
        };
        let table = cx.entity().downgrade();
        let editor = self.filter_editor.clone();
        let content_editor = editor.clone();
        h_flex()
            .size_full()
            .px_2()
            .gap_1()
            .overflow_hidden()
            .child(div().font_semibold().truncate().child(col.name.clone()))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(col.type_name.clone()),
            )
            .child(div().flex_1())
            .child(
                Popover::new(("column-filter", col_ix))
                    .open(self.filter_open == Some(col_ix))
                    .on_open_change(move |open, window, cx| {
                        table
                            .update(cx, |t, cx| {
                                t.delegate_mut().filter_open = open.then_some(col_ix);
                                cx.notify();
                            })
                            .ok();
                        if *open {
                            editor.update(cx, |e, cx| e.open(col_ix, window, cx));
                        }
                    })
                    .trigger(
                        Button::new(("filter-button", col_ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::Funnel).text_color(funnel_color))
                            .tooltip(if active {
                                "Column filter (active)"
                            } else {
                                "Filter this column"
                            }),
                    )
                    .content(move |_, _, _| content_editor.clone()),
            )
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.editing == Some((self.row_ref(row_ix), col_ix)) {
            return h_flex()
                .size_full()
                .px_1()
                .items_center()
                .child(
                    div()
                        .w_full()
                        .child(Input::new(&self.cell_input).small().appearance(false)),
                )
                .into_any_element();
        }
        let theme = cx.theme();
        // (text, is a placeholder like NULL, right-aligned)
        let (mut text, placeholder, numeric, edited, row_state) = match self.row_ref(row_ix) {
            RowRef::Data(ix) => {
                let deleted = self.pending.deletes.contains(&ix);
                let state = if deleted { Some(theme.danger) } else { None };
                match self.pending.cell(ix, col_ix) {
                    Some(None) => ("NULL".to_string(), true, false, true, state),
                    Some(Some(t)) => (t.clone(), false, false, true, state),
                    None => {
                        let v = &self.data.data_row(ix)[col_ix];
                        (
                            v.display().into_owned(),
                            matches!(v, Value::Null | Value::Unsupported(_)),
                            v.is_numeric(),
                            false,
                            state,
                        )
                    }
                }
            }
            RowRef::New(i) => {
                let state = Some(theme.success);
                match self.pending.inserts.get(i).and_then(|r| r[col_ix].clone()) {
                    None => ("<default>".to_string(), true, false, false, state),
                    Some(None) => ("NULL".to_string(), true, false, true, state),
                    Some(Some(t)) => (t, false, false, true, state),
                }
            }
        };
        // Keep cells on one line; the value viewer shows all of it.
        if let Some(pos) = text.find('\n') {
            text.truncate(pos);
            text.push_str(" …");
        }
        let deleted = row_state == Some(theme.danger);
        h_flex()
            .size_full()
            .px_2()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .when_some(row_state, |this, color| this.bg(color.opacity(0.12)))
            .when(edited, |this| this.bg(theme.warning.opacity(0.28)))
            .when(numeric, |this| this.justify_end())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(deleted, |this| this.line_through())
                    .when(placeholder, |this| {
                        this.italic().text_color(theme.muted_foreground)
                    })
                    .child(text),
            )
            .into_any_element()
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let mut menu = menu;
        if self.editable {
            menu = edit_menu(menu, self.panel.clone(), self.set_ix, row_ix).separator();
        }
        grid_menu(menu, self.panel.clone(), self.set_ix, Some(row_ix))
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.current_text(row_ix, col_ix).into())
    }
}

/// Copy / export entries shared by the context menu and the toolbar.
fn grid_menu(
    menu: PopupMenu,
    panel: WeakEntity<ResultsPanel>,
    set_ix: usize,
    row: Option<usize>,
) -> PopupMenu {
    let item = |label: String, target: Target, format: Option<Format>| {
        let panel = panel.clone();
        PopupMenuItem::new(label).on_click(move |_, window, cx| {
            panel
                .update(cx, |p, cx| match format {
                    Some(f) => p.copy_as(set_ix, target, f, window, cx),
                    None => p.copy_selection(set_ix, window, cx),
                })
                .ok();
        })
    };
    let one = row.map_or(Target::Selection, Target::Row);
    let mut menu = menu.item(item("Copy".into(), one, None).icon(IconName::Copy));
    menu = menu.separator();
    for f in Format::ALL {
        menu = menu.item(item(format!("Copy row as {f}"), one, Some(f)));
    }
    menu = menu.separator();
    for f in Format::ALL {
        menu = menu.item(item(format!("Copy all rows as {f}"), Target::All, Some(f)));
    }
    menu
}

/// "Filter by this value" entries for the cell at (`row`, `col`).
fn filter_menu(
    menu: PopupMenu,
    panel: WeakEntity<ResultsPanel>,
    set_ix: usize,
    row: usize,
    col: usize,
) -> PopupMenu {
    let item = |label: &str, exclude: bool| {
        let panel = panel.clone();
        PopupMenuItem::new(label.to_owned()).on_click(move |_, _, cx| {
            panel
                .update(cx, |p, cx| p.filter_by_cell(set_ix, row, col, exclude, cx))
                .ok();
        })
    };
    menu.item(item("Filter by this value", false).icon(IconName::Funnel))
        .item(item("Exclude this value", true))
}

/// Editing entries of the row context menu.
fn edit_menu(
    menu: PopupMenu,
    panel: WeakEntity<ResultsPanel>,
    set_ix: usize,
    row: usize,
) -> PopupMenu {
    let item =
        |label: &str,
         f: fn(&mut ResultsPanel, usize, usize, &mut Window, &mut Context<ResultsPanel>)| {
            let panel = panel.clone();
            PopupMenuItem::new(label.to_owned()).on_click(move |_, window, cx| {
                panel.update(cx, |p, cx| f(p, set_ix, row, window, cx)).ok();
            })
        };
    menu.item(item("Edit cell", |p, s, _, w, cx| {
        p.edit_selected(s, w, cx)
    }))
    .item(item("Set NULL", |p, s, _, w, cx| p.set_null(s, w, cx)))
    .item(item("Add row", |p, s, _, w, cx| p.add_row(s, w, cx)))
    .item(item("Duplicate row", |p, s, r, _, cx| {
        p.duplicate_row(s, r, cx)
    }))
    .item(item("Delete / restore row", |p, s, r, _, cx| {
        p.toggle_delete_row(s, r, cx)
    }))
    .item(item("Revert row", |p, s, r, _, cx| p.revert_row(s, r, cx)))
}

// ----- log --------------------------------------------------------------------

enum LogStatus {
    Running,
    Rows { count: u64, elapsed: Duration },
    Affected { count: u64, elapsed: Duration },
    Failed(String),
    Cancelled,
    Info,
}

struct LogEntry {
    /// One-line preview of the statement, or an informational message.
    text: SharedString,
    status: LogStatus,
}

/// Whether a result set can be edited.
enum Editability {
    /// The statement is still streaming rows.
    Loading,
    /// Waiting for a schema's metadata.
    Resolving(String),
    ReadOnly(SharedString),
    Editable(EditTarget),
}

struct ResultSet {
    title: SharedString,
    table: Entity<TableState<ResultDelegate>>,
    filter: Entity<InputState>,
    /// Table the rows came from, as the default INSERT target.
    source_table: Option<String>,
    summary: Option<SharedString>,
    /// The statement that produced the rows.
    sql: String,
    /// Original query before server-side pagination/filter/sort wrapping.
    base_sql: String,
    server_mode: bool,
    page: usize,
    page_size: usize,
    #[allow(dead_code)]
    total_rows: Option<u64>,
    edit: Editability,
    _subscriptions: Vec<Subscription>,
}

pub enum ResultsEvent {
    /// Save staged changes of a result set (the console runs them).
    Submit {
        set_ix: usize,
        table: String,
        changes: Vec<Change>,
    },
    /// Reload a result set from the server with rewritten SQL (pagination/filter/sort).
    ReloadServer {
        #[allow(dead_code)]
        set_ix: usize,
        sql: String,
    },
}

impl EventEmitter<ResultsEvent> for ResultsPanel {}

// ----- panel ------------------------------------------------------------------

pub struct ResultsPanel {
    log: Vec<LogEntry>,
    sets: Vec<ResultSet>,
    /// 0 = Output, n = sets[n - 1].
    active: usize,
    /// Set receiving the rows of the running statement, if any.
    current_set: Option<usize>,
    /// Rows received for the running statement (also when not displayed).
    current_rows: u64,
    current_sql: String,
    statement_count: usize,
    dialect: Dialect,
    show_value: bool,
    viewer: Entity<EditorState>,
    viewer_title: SharedString,
    metadata: Entity<Metadata>,
    /// Schema for unqualified table names (MySQL console on another database).
    default_schema: Option<String>,
    /// The connection rejects writes.
    read_only: bool,
    /// A save is running (no edits meanwhile).
    saving: bool,
    preview: Entity<EditorState>,
    /// Where the last right button press in a grid happened.
    right_press: Option<Point<Pixels>>,
    /// The open cell context menu, where it is shown.
    cell_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    _metadata_subscription: Subscription,
}

impl ResultsPanel {
    pub fn new(metadata: Entity<Metadata>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let viewer = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(false)
                .soft_wrap(true)
        });
        let preview = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .soft_wrap(true)
        });
        let metadata_subscription = Self::observe_metadata(&metadata, cx);
        Self {
            log: Vec::new(),
            sets: Vec::new(),
            active: 0,
            current_set: None,
            current_rows: 0,
            current_sql: String::new(),
            statement_count: 0,
            dialect: Dialect::Generic,
            show_value: false,
            viewer,
            viewer_title: "Select a cell".into(),
            metadata,
            default_schema: None,
            read_only: false,
            saving: false,
            preview,
            right_press: None,
            cell_menu: None,
            _metadata_subscription: metadata_subscription,
        }
    }

    /// Results waiting for a schema become editable once it loads.
    fn observe_metadata(metadata: &Entity<Metadata>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(metadata, |this, _, cx| {
            for ix in 0..this.sets.len() {
                if matches!(this.sets[ix].edit, Editability::Resolving(_)) {
                    this.resolve_edit(ix, cx);
                }
            }
        })
    }

    /// The console switched database.
    pub fn set_metadata(
        &mut self,
        metadata: Entity<Metadata>,
        default_schema: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self._metadata_subscription = Self::observe_metadata(&metadata, cx);
        self.metadata = metadata;
        self.default_schema = default_schema;
    }

    pub fn set_source_info(&mut self, dialect: Dialect, read_only: bool) {
        self.dialect = dialect;
        self.read_only = read_only;
    }

    /// Whether anything has run since the last clear.
    pub fn has_results(&self) -> bool {
        !self.sets.is_empty() || !self.log.is_empty()
    }

    /// Staged changes across every result set.
    pub fn pending_count(&self, cx: &App) -> usize {
        self.sets
            .iter()
            .map(|s| s.table.read(cx).delegate().pending.count())
            .sum()
    }

    /// Forget previous results before a new run.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.log.clear();
        self.sets.clear();
        self.active = 0;
        self.current_set = None;
        self.statement_count = 0;
        cx.notify();
    }

    pub fn info(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.log.push(LogEntry {
            text: text.into(),
            status: LogStatus::Info,
        });
        cx.notify();
    }

    /// A statement starts running.
    pub fn begin(&mut self, sql: &str, cx: &mut Context<Self>) {
        self.statement_count += 1;
        self.current_set = None;
        self.current_rows = 0;
        self.current_sql = sql.to_owned();
        self.log.push(LogEntry {
            text: preview(sql).into(),
            status: LogStatus::Running,
        });
        cx.notify();
    }

    pub fn apply(&mut self, event: QueryEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            QueryEvent::Columns(columns) if !columns.is_empty() => {
                if self.sets.len() < MAX_RESULT_SETS {
                    self.add_set(columns, window, cx);
                }
            }
            QueryEvent::Columns(_) => {}
            QueryEvent::Rows(rows) => {
                self.current_rows += rows.len() as u64;
                if let Some(ix) = self.current_set {
                    self.sets[ix].table.update(cx, |t, cx| {
                        let d = t.delegate_mut();
                        let first_batch = d.data.len() == 0;
                        d.data.push(rows);
                        if first_batch {
                            d.widths = (0..d.data.columns.len())
                                .map(|i| px(d.data.estimate_width(i)))
                                .collect();
                            t.refresh(cx);
                        }
                        cx.notify();
                    });
                }
            }
            QueryEvent::Done {
                rows_affected,
                elapsed,
            } => {
                let status = if let Some(ix) = self.current_set {
                    let count = self.current_rows;
                    self.sets[ix].summary = Some(
                        format!("{count} rows in {}", format_ms(elapsed.as_millis() as u64)).into(),
                    );
                    // Apply any sort/filter the user set while rows were arriving.
                    self.sets[ix].table.update(cx, |t, cx| {
                        t.delegate_mut().data.refresh();
                        cx.notify();
                    });
                    self.sets[ix].sql = self.current_sql.clone();
                    self.resolve_edit(ix, cx);
                    LogStatus::Rows { count, elapsed }
                } else if self.current_rows > 0 {
                    LogStatus::Rows {
                        count: self.current_rows,
                        elapsed,
                    }
                } else {
                    LogStatus::Affected {
                        count: rows_affected.unwrap_or(0),
                        elapsed,
                    }
                };
                if let Some(entry) = self.log.last_mut() {
                    entry.status = status;
                }
            }
        }
        cx.notify();
    }

    fn add_set(&mut self, columns: Vec<Column>, window: &mut Window, cx: &mut Context<Self>) {
        let set_ix = self.sets.len();
        let panel = cx.entity().downgrade();
        let cell_input = cx.new(|cx| InputState::new(window, cx));
        let filter_editor = cx.new(|cx| ColumnFilterEditor::new(window, cx));
        let editor_for_table = filter_editor.clone();
        let table = cx.new(|cx| {
            let delegate = ResultDelegate {
                data: ResultData::new(columns),
                widths: Vec::new(),
                panel,
                set_ix,
                pending: PendingEdits::default(),
                editing: None,
                edit_focused: false,
                cell_input: cell_input.clone(),
                editable: false,
                filter_editor: editor_for_table,
                filter_open: None,
            };
            TableState::new(delegate, window, cx)
                .cell_selectable(true)
                .row_selectable(true)
        });
        filter_editor.update(cx, |e, _| e.set_table(table.downgrade()));
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter rows…  (or column: text)"));
        let subscriptions = vec![
            // Filter counts and chips live in the panel.
            cx.observe(&table, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &table,
                window,
                move |this, _, event: &TableEvent, window, cx| match event {
                    TableEvent::SelectCell(..)
                    | TableEvent::SelectRow(_)
                    | TableEvent::SelectColumn(_) => {
                        this.update_viewer(set_ix, window, cx);
                    }
                    // DataTable's own menu never opens on a cell: the cell's
                    // right-click handler stops the event before the table's
                    // menu trigger sees it. Show ours at the pointer instead.
                    TableEvent::RightClickedCell(row, col) => {
                        this.open_cell_menu(set_ix, *row, *col, window, cx);
                    }
                    TableEvent::DoubleClickedCell(row, col) => {
                        if matches!(this.sets[set_ix].edit, Editability::Editable(_)) {
                            this.start_edit(set_ix, *row, *col, window, cx);
                        } else {
                            this.show_value = true;
                            this.update_viewer(set_ix, window, cx);
                        }
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &cell_input,
                window,
                move |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.commit_edit(set_ix, true, window, cx),
                    InputEvent::Focus => {
                        this.sets[set_ix].table.update(cx, |t, _| {
                            t.delegate_mut().edit_focused = true;
                        });
                    }
                    InputEvent::Blur => {
                        let focused = this.sets[set_ix].table.read(cx).delegate().edit_focused;
                        if focused {
                            this.commit_edit(set_ix, false, window, cx);
                        }
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &filter,
                window,
                move |this, input, event: &InputEvent, _, cx| {
                    if let InputEvent::Change = event {
                        let text = input.read(cx).value().to_string();
                        this.sets[set_ix].table.update(cx, |t, cx| {
                            t.delegate_mut().data.set_filter(&text);
                            cx.notify();
                        });
                        cx.notify();
                    }
                },
            ),
        ];
        self.sets.push(ResultSet {
            title: format!("Result {}", set_ix + 1).into(),
            table,
            filter,
            source_table: tabula_sql::source_table(&self.current_sql, self.dialect),
            summary: None,
            sql: self.current_sql.clone(),
            base_sql: self.current_sql.clone(),
            server_mode: false,
            page: 0,
            page_size: 500,
            total_rows: None,
            edit: Editability::Loading,
            _subscriptions: subscriptions,
        });
        self.current_set = Some(set_ix);
        self.active = set_ix + 1;
    }

    /// The running statement failed (or was cancelled).
    pub fn fail(&mut self, error: &Error, location: Option<String>, cx: &mut Context<Self>) {
        let status = match error {
            Error::Cancelled => LogStatus::Cancelled,
            e => LogStatus::Failed(with_location(&e.to_string(), location.as_deref())),
        };
        match self.log.last_mut() {
            Some(entry) if matches!(entry.status, LogStatus::Running) => entry.status = status,
            _ => self.log.push(LogEntry {
                text: SharedString::default(),
                status,
            }),
        }
        self.active = 0;
        cx.notify();
    }

    /// A statement is still marked as running when the run stops early.
    pub fn finish(&mut self, cx: &mut Context<Self>) {
        for entry in &mut self.log {
            if matches!(entry.status, LogStatus::Running) {
                entry.status = LogStatus::Cancelled;
            }
        }
        cx.notify();
    }

    // ----- copy / export ------------------------------------------------------

    fn export_options(&self, set_ix: usize) -> Options {
        Options {
            table: self.sets[set_ix]
                .source_table
                .clone()
                .unwrap_or_else(|| "my_table".into()),
            dialect: self.dialect,
            ..Options::default()
        }
    }

    /// Ctrl+C: the selected cell's value, row (TSV) or column (one per line).
    fn copy_selection(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.sets[set_ix].table.read(cx);
        let data = &table.delegate().data;
        let fetched = data.visible_len();
        let text = match table.selection() {
            TableSelection::Cell(r, _) | TableSelection::Row(r) if r >= fetched => return,
            TableSelection::Cell(r, c) => raw_text(&data.visible_row(r)[c]),
            TableSelection::Row(r) => {
                let opts = Options {
                    header: false,
                    ..Options::default()
                };
                tabula_export::to_string(Format::Tsv, &data.columns, [data.visible_row(r)], &opts)
                    .trim_end()
                    .to_owned()
            }
            TableSelection::Column(c) => (0..data.visible_len())
                .map(|r| raw_text(&data.visible_row(r)[c]))
                .collect::<Vec<_>>()
                .join("\n"),
            TableSelection::None => return,
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notification(Notification::info("Copied to clipboard"), cx);
    }

    fn copy_as(
        &mut self,
        set_ix: usize,
        target: Target,
        format: Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = self.export_options(set_ix);
        let table = self.sets[set_ix].table.read(cx);
        let data = &table.delegate().data;
        let row = match target {
            Target::Row(r) => Some(r),
            Target::Selection => match table.selection() {
                TableSelection::Row(r) | TableSelection::Cell(r, _) => Some(r),
                _ => None,
            },
            Target::All => None,
        };
        let (text, count) = match row {
            Some(r) if r < data.visible_len() => (
                tabula_export::to_string(format, &data.columns, [data.visible_row(r)], &options),
                1,
            ),
            _ => {
                let snapshot = data.snapshot();
                (
                    tabula_export::to_string(format, &snapshot.columns, snapshot.rows(), &options),
                    snapshot.len(),
                )
            }
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notification(
            Notification::info(format!("Copied {count} row(s) as {format}")),
            cx,
        );
    }

    /// Ask for a file and write the visible rows of a result set to it.
    fn export(
        &mut self,
        set_ix: usize,
        format: Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = self.export_options(set_ix);
        let snapshot = self.sets[set_ix].table.read(cx).delegate().data.snapshot();
        let base = self.sets[set_ix]
            .source_table
            .as_deref()
            .map(|t| t.rsplit('.').next().unwrap_or(t).to_owned())
            .unwrap_or_else(|| "result".into());
        let suggested = format!("{base}.{}", format.extension());
        let dir = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let picked = cx.prompt_for_new_path(&dir, Some(&suggested));

        cx.spawn_in(window, async move |_, cx| {
            let path = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    return notify(
                        cx,
                        Notification::error(format!("Cannot open the file dialog: {e}")),
                    );
                }
                Err(_) => return,
            };
            let target = path.clone();
            let written = cx
                .background_spawn(async move {
                    let file = std::fs::File::create(&target)?;
                    let mut out = std::io::BufWriter::new(file);
                    let n = tabula_export::write(
                        &mut out,
                        format,
                        &snapshot.columns,
                        snapshot.rows(),
                        &options,
                    )?;
                    out.flush()?;
                    Ok::<_, std::io::Error>(n)
                })
                .await;
            let note = match written {
                Ok(n) => Notification::success(format!("Exported {n} rows to {}", path.display())),
                Err(e) => Notification::error(format!("Export to {} failed: {e}", path.display())),
            };
            notify(cx, note);
        })
        .detach();
    }

    /// The context menu of a right-clicked cell: filter, edit, copy.
    fn open_cell_menu(
        &mut self,
        set_ix: usize,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(position) = self.right_press.take() else {
            tracing::debug!("cell menu: no right press recorded");
            return;
        };
        tracing::debug!("cell menu at {position:?} for cell ({row}, {col})");
        // Menu entries act on the selection: select the cell under the pointer.
        self.sets[set_ix]
            .table
            .update(cx, |t, cx| t.set_selected_cell(row, col, cx));
        let panel = cx.entity().downgrade();
        let editable = self.can_edit(set_ix);
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let mut menu = filter_menu(menu, panel.clone(), set_ix, row, col).separator();
            if editable {
                menu = edit_menu(menu, panel.clone(), set_ix, row).separator();
            }
            grid_menu(menu, panel.clone(), set_ix, Some(row))
        });
        menu.focus_handle(cx).focus(window, cx);
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.cell_menu = None;
            cx.notify();
        });
        self.cell_menu = Some((menu, position, subscription));
        cx.notify();
    }

    // ----- column filters -----------------------------------------------------

    /// Filter (or exclude) a cell's value in its column.
    fn filter_by_cell(
        &mut self,
        set_ix: usize,
        row: usize,
        col: usize,
        exclude: bool,
        cx: &mut Context<Self>,
    ) {
        let table = self.sets[set_ix].table.clone();
        let filter = {
            let data = &table.read(cx).delegate().data;
            if row >= data.visible_len() {
                return;
            }
            match &data.visible_row(row)[col] {
                Value::Null => ColumnFilter::Condition {
                    op: if exclude {
                        FilterOp::IsNotNull
                    } else {
                        FilterOp::IsNull
                    },
                    value: String::new(),
                },
                v => ColumnFilter::Condition {
                    op: if exclude {
                        FilterOp::NotEquals
                    } else {
                        FilterOp::Equals
                    },
                    value: v.display().into_owned(),
                },
            }
        };
        self.set_column_filter(set_ix, col, Some(filter), cx);
    }

    fn set_column_filter(
        &mut self,
        set_ix: usize,
        col: usize,
        filter: Option<ColumnFilter>,
        cx: &mut Context<Self>,
    ) {
        self.sets[set_ix].table.update(cx, |t, cx| {
            t.delegate_mut().data.set_column_filter(col, filter);
            t.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    fn clear_column_filters(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        self.sets[set_ix].table.update(cx, |t, cx| {
            t.delegate_mut().data.clear_column_filters();
            t.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    fn render_filter_chips(&self, set_ix: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let data = &self.sets[set_ix].table.read(cx).delegate().data;
        let filters: Vec<(usize, String, String)> = data
            .column_filters()
            .iter()
            .map(|(c, f)| (*c, data.columns[*c].name.clone(), f.describe()))
            .collect();
        if filters.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let chips = filters.into_iter().map(|(col, name, text)| {
            h_flex()
                .id(("filter-chip", col))
                .gap_1()
                .pl_2()
                .pr_0p5()
                .rounded_md()
                .border_1()
                .border_color(theme.primary.opacity(0.5))
                .bg(theme.primary.opacity(0.08))
                .text_xs()
                .child(
                    Icon::new(IconName::Funnel)
                        .xsmall()
                        .text_color(theme.primary),
                )
                .child(div().font_semibold().child(name))
                .child(div().truncate().max_w(px(260.)).child(text))
                .child(
                    Button::new(("remove-filter", col))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Remove this filter")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_column_filter(set_ix, col, None, cx);
                        })),
                )
        });
        Some(
            h_flex()
                .flex_wrap()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .children(chips)
                .child(
                    Button::new("clear-filters")
                        .xsmall()
                        .ghost()
                        .label("Clear all")
                        .on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.clear_column_filters(set_ix, cx)
                            }),
                        ),
                )
                .into_any_element(),
        )
    }

    // ----- editing ------------------------------------------------------------

    /// Decide whether a finished result set can be edited.
    fn resolve_edit(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        let set = &self.sets[set_ix];
        let columns: Vec<String> = set
            .table
            .read(cx)
            .delegate()
            .data
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let meta = self.metadata.read(cx);
        let edit = if self.read_only {
            Editability::ReadOnly("the connection is read-only".into())
        } else if meta.status == MetaStatus::Loading {
            Editability::Resolving(String::new())
        } else {
            match crate::edit::resolve_target(
                &set.sql,
                self.dialect,
                &columns,
                &meta.catalog(),
                self.default_schema.as_deref(),
            ) {
                Ok(target) => Editability::Editable(target),
                Err(Resolve::ReadOnly(reason)) => Editability::ReadOnly(reason.into()),
                Err(Resolve::NeedSchema(schema)) => match meta.error(&schema) {
                    Some(e) => {
                        Editability::ReadOnly(format!("cannot load schema {schema}: {e}").into())
                    }
                    None => Editability::Resolving(schema),
                },
            }
        };
        if let Editability::Resolving(schema) = &edit
            && !schema.is_empty()
        {
            let schema = schema.clone();
            self.metadata
                .update(cx, |m, cx| m.ensure_schema(&schema, cx));
        }
        let editable = matches!(edit, Editability::Editable(_));
        self.sets[set_ix].edit = edit;
        self.sets[set_ix].table.update(cx, |t, cx| {
            t.delegate_mut().editable = editable;
            cx.notify();
        });
        cx.notify();
    }

    fn can_edit(&self, set_ix: usize) -> bool {
        !self.saving && matches!(self.sets[set_ix].edit, Editability::Editable(_))
    }

    fn start_edit(
        &mut self,
        set_ix: usize,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_edit(set_ix) {
            return;
        }
        let table = self.sets[set_ix].table.clone();
        let (row_ref, text, input) = {
            let d = table.read(cx).delegate();
            if row >= d.data.visible_len() + d.pending.inserts.len() {
                return;
            }
            let row_ref = d.row_ref(row);
            if matches!(row_ref, RowRef::Data(ix) if d.pending.deletes.contains(&ix)) {
                return;
            }
            (row_ref, d.current_text(row, col), d.cell_input.clone())
        };
        table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = Some((row_ref, col));
            d.edit_focused = false;
            cx.notify();
        });
        input.update(cx, |i, cx| i.set_value(text, window, cx));
        // Focus once the editor is on screen: focusing an element that is not
        // rendered yet is dropped (and reported as a blur).
        window.on_next_frame(move |window, cx| {
            input.update(cx, |i, cx| i.focus(window, cx));
        });
    }

    /// Stage the edited cell's text. `refocus` returns focus to the grid.
    fn commit_edit(
        &mut self,
        set_ix: usize,
        refocus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(set) = self.sets.get(set_ix) else {
            return;
        };
        let table = set.table.clone();
        let Some((row, col)) = table.read(cx).delegate().editing else {
            return;
        };
        let text = table
            .read(cx)
            .delegate()
            .cell_input
            .read(cx)
            .value()
            .to_string();
        table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = None;
            stage(d, row, col, Some(text));
            cx.notify();
        });
        if refocus {
            let handle = table.focus_handle(cx);
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    fn cancel_edit(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.sets[set_ix].table.clone();
        table.update(cx, |t, cx| {
            t.delegate_mut().editing = None;
            cx.notify();
        });
        let handle = table.focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Finish an edit in progress (before submitting or previewing).
    fn finish_editing(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        let table = self.sets[set_ix].table.clone();
        let Some((row, col)) = table.read(cx).delegate().editing else {
            return;
        };
        let text = table
            .read(cx)
            .delegate()
            .cell_input
            .read(cx)
            .value()
            .to_string();
        table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = None;
            stage(d, row, col, Some(text));
            cx.notify();
        });
    }

    fn selected_cell(&self, set_ix: usize, cx: &App) -> Option<(usize, usize)> {
        match self.sets[set_ix].table.read(cx).selection() {
            TableSelection::Cell(r, c) => Some((r, c)),
            _ => None,
        }
    }

    fn selected_row(&self, set_ix: usize, cx: &App) -> Option<usize> {
        match self.sets[set_ix].table.read(cx).selection() {
            TableSelection::Cell(r, _) | TableSelection::Row(r) => Some(r),
            _ => None,
        }
    }

    fn edit_selected(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, c)) = self.selected_cell(set_ix, cx) {
            self.start_edit(set_ix, r, c, window, cx);
        }
    }

    fn set_null(&mut self, set_ix: usize, _: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit(set_ix) {
            return;
        }
        let Some((r, c)) = self.selected_cell(set_ix, cx) else {
            return;
        };
        self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let row = d.row_ref(r);
            if !matches!(row, RowRef::Data(ix) if d.pending.deletes.contains(&ix)) {
                stage(d, row, c, None);
            }
            cx.notify();
        });
        cx.notify();
    }

    fn add_row(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit(set_ix) {
            return;
        }
        let row = self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let columns = d.data.columns.len();
            let i = d.pending.add_row(columns);
            let row = d.data.visible_len() + i;
            t.refresh(cx);
            t.scroll_to_row(row, cx);
            t.set_selected_cell(row, 0, cx);
            row
        });
        self.start_edit(set_ix, row, 0, window, cx);
    }

    fn duplicate_row(&mut self, set_ix: usize, row: usize, cx: &mut Context<Self>) {
        if !self.can_edit(set_ix) {
            return;
        }
        let pk_cols: Vec<usize> = match &self.sets[set_ix].edit {
            Editability::Editable(target) => target.key.clone(),
            _ => Vec::new(),
        };
        self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let columns = d.data.columns.len();
            let values: Vec<Option<Option<String>>> = match d.row_ref(row) {
                RowRef::Data(ix) => {
                    let src = d.data.row(ix);
                    (0..columns)
                        .map(|c| {
                            if pk_cols.contains(&c) {
                                None
                            } else if matches!(src[c], Value::Null) {
                                Some(None)
                            } else {
                                Some(Some(crate::edit::edit_text(&src[c])))
                            }
                        })
                        .collect()
                }
                RowRef::New(i) => match d.pending.inserts.get(i) {
                    Some(src) => (0..columns)
                        .map(|c| {
                            if pk_cols.contains(&c) {
                                None
                            } else {
                                src.get(c).cloned().flatten()
                            }
                        })
                        .collect(),
                    None => return,
                },
            };
            d.pending.inserts.push(values);
            let new_row = d.data.visible_len() + d.pending.inserts.len() - 1;
            t.refresh(cx);
            t.scroll_to_row(new_row, cx);
            t.set_selected_cell(new_row, 0, cx);
        });
        cx.notify();
    }

    fn toggle_delete_row(&mut self, set_ix: usize, row: usize, cx: &mut Context<Self>) {
        if !self.can_edit(set_ix) {
            return;
        }
        self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = None;
            match d.row_ref(row) {
                RowRef::Data(ix) => d.pending.toggle_delete(ix),
                RowRef::New(i) if i < d.pending.inserts.len() => {
                    d.pending.inserts.remove(i);
                    t.refresh(cx);
                }
                RowRef::New(_) => {}
            }
            cx.notify();
        });
        cx.notify();
    }

    fn delete_selected(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(set_ix, cx) {
            self.toggle_delete_row(set_ix, row, cx);
        }
    }

    fn revert_row(&mut self, set_ix: usize, row: usize, cx: &mut Context<Self>) {
        self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = None;
            match d.row_ref(row) {
                RowRef::Data(ix) => d.pending.revert_row(ix),
                RowRef::New(i) if i < d.pending.inserts.len() => {
                    d.pending.inserts.remove(i);
                    t.refresh(cx);
                }
                RowRef::New(_) => {}
            }
            cx.notify();
        });
        cx.notify();
    }

    fn revert_all(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        self.sets[set_ix].table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.editing = None;
            d.pending = PendingEdits::default();
            t.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// Statements that save the staged changes of a result set.
    fn changes(&mut self, set_ix: usize, cx: &mut Context<Self>) -> Option<(String, Vec<Change>)> {
        self.finish_editing(set_ix, cx);
        let Editability::Editable(target) = &self.sets[set_ix].edit else {
            return None;
        };
        let d = self.sets[set_ix].table.read(cx).delegate();
        let changes = target.changes(&d.pending, |ix| d.data.data_row(ix));
        (!changes.is_empty()).then(|| (target.table.clone(), changes))
    }

    fn preview(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((table, changes)) = self.changes(set_ix, cx) else {
            return;
        };
        let text = changes
            .iter()
            .map(|c| format!("{};", c.sql))
            .collect::<Vec<_>>()
            .join("\n");
        self.preview
            .update(cx, |p, cx| p.set_value(text, window, cx));
        let preview = self.preview.clone();
        let panel = cx.entity().downgrade();
        let count = changes.len();
        window.open_dialog(cx, move |dialog, _, _| {
            let panel = panel.clone();
            dialog
                .title(format!("{count} pending change(s) to {table}"))
                .w(px(760.))
                .child(
                    div()
                        .h(px(300.))
                        .child(Editor::new(&preview).readonly(true).h_full()),
                )
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("submit-preview")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label("Submit")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                panel.update(cx, |p, cx| p.submit(set_ix, window, cx)).ok();
                            }),
                    ),
                )
        });
    }

    fn submit(&mut self, set_ix: usize, _: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some((table, changes)) = self.changes(set_ix, cx) else {
            return;
        };
        self.saving = true;
        cx.emit(ResultsEvent::Submit {
            set_ix,
            table,
            changes,
        });
        cx.notify();
    }

    /// The console saved the changes: show the rows as stored.
    pub fn edits_saved(
        &mut self,
        set_ix: usize,
        saved: Vec<(ChangeKind, Option<Row>)>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        let Some(set) = self.sets.get(set_ix) else {
            return;
        };
        set.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            let pending = std::mem::take(&mut d.pending);
            d.editing = None;
            let mut inserted = Vec::new();
            for (kind, row) in saved {
                match kind {
                    ChangeKind::Update { row: ix } => {
                        let new = row.unwrap_or_else(|| {
                            let mut merged = d.data.data_row(ix).clone();
                            if let Some(cells) = pending.updates.get(&ix) {
                                for (&c, v) in cells {
                                    merged[c] = typed_value(v);
                                }
                            }
                            merged
                        });
                        d.data.replace_row(ix, new);
                    }
                    ChangeKind::Insert { index } => {
                        let new = row.unwrap_or_else(|| {
                            pending.inserts[index]
                                .iter()
                                .map(|v| v.as_ref().map_or(Value::Null, typed_value))
                                .collect()
                        });
                        inserted.push(new);
                    }
                    ChangeKind::Delete { .. } => {}
                }
            }
            d.data.push(inserted);
            d.data.remove_rows(&pending.deletes);
            d.data.refresh();
            t.refresh(cx);
            cx.notify();
        });
        // The footer described the fetch; say what the grid holds now.
        let rows = self.sets[set_ix].table.read(cx).delegate().data.len();
        self.sets[set_ix].summary = Some(format!("{rows} rows · changes saved").into());
        cx.notify();
    }

    /// Saving failed; the staged changes stay for another try.
    pub fn save_failed(&mut self, cx: &mut Context<Self>) {
        self.saving = false;
        cx.notify();
    }

    // ----- value viewer -------------------------------------------------------

    fn update_viewer(&mut self, set_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.show_value {
            cx.notify();
            return;
        }
        let table = self.sets[set_ix].table.read(cx);
        let data = &table.delegate().data;
        let fetched = data.visible_len();
        let (title, text): (String, String) = match table.selection() {
            TableSelection::Cell(r, _) | TableSelection::Row(r) if r >= fetched => {
                ("New row".into(), String::new())
            }
            TableSelection::Cell(r, c) => {
                let col = &data.columns[c];
                (
                    format!("{} ({})", col.name, col.type_name),
                    viewer_text(&data.visible_row(r)[c]),
                )
            }
            TableSelection::Row(r) => (
                format!("Row {}", r + 1),
                data.columns
                    .iter()
                    .zip(data.visible_row(r))
                    .map(|(c, v)| format!("{}: {}", c.name, viewer_text(v)))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => ("Select a cell".into(), String::new()),
        };
        self.viewer_title = title.into();
        self.viewer
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
    }

    // ----- rendering ----------------------------------------------------------

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = |ix: usize, label: SharedString, active: bool, cx: &mut Context<Self>| {
            div()
                .id(("result-tab", ix))
                .px_3()
                .py_1()
                .text_sm()
                .cursor_pointer()
                .border_b_2()
                .when(active, |this| {
                    this.border_color(cx.theme().primary).font_semibold()
                })
                .when(!active, |this| {
                    this.border_color(gpui_kit::transparent_black())
                        .text_color(cx.theme().muted_foreground)
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active = ix;
                    cx.notify();
                }))
        };
        let errors = self
            .log
            .iter()
            .any(|e| matches!(e.status, LogStatus::Failed(_)));
        let output_label: SharedString = if errors {
            "Output ●".into()
        } else {
            "Output".into()
        };

        let mut tabs = vec![tab(0, output_label, self.active == 0, cx).into_any_element()];
        for (i, set) in self.sets.iter().enumerate() {
            let rows = set.table.read(cx).delegate().data.len();
            let label = format!("{} ({rows})", set.title).into();
            tabs.push(tab(i + 1, label, self.active == i + 1, cx).into_any_element());
        }
        h_flex()
            .id("result-tabs")
            .overflow_x_scroll()
            .border_b_1()
            .border_color(cx.theme().border)
            .children(tabs)
    }

    fn render_grid_toolbar(&self, set_ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let set = &self.sets[set_ix];
        let data = &set.table.read(cx).delegate().data;
        let count: SharedString = if data.is_filtered() {
            format!("{} of {} rows", data.visible_len(), data.len()).into()
        } else {
            format!("{} rows", data.len()).into()
        };
        let panel = cx.entity().downgrade();
        let export_panel = panel.clone();

        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .w(px(280.))
                    .child(Input::new(&set.filter).small().cleanable(true)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(count),
            )
            .child(
                Button::new(("server-mode", set_ix))
                    .small()
                    .ghost()
                    .label(if set.server_mode { "Server" } else { "Client" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_server_mode(set_ix, cx);
                    })),
            )
            .when(set.server_mode, |el| {
                let page = set.page;
                el.child(
                    Button::new(("prev-page", set_ix))
                        .small()
                        .ghost()
                        .label("Prev")
                        .disabled(page == 0)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_page(set_ix, page.saturating_sub(1), cx);
                        })),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("Page {}", page + 1)),
                )
                .child(
                    Button::new(("next-page", set_ix))
                        .small()
                        .ghost()
                        .label("Next")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_page(set_ix, page + 1, cx);
                        })),
                )
            })
            .child(div().flex_1())
            .child(self.render_edit_controls(set_ix, cx))
            .child(
                Button::new("copy-menu")
                    .small()
                    .ghost()
                    .icon(IconName::Copy)
                    .label("Copy")
                    .dropdown_menu(move |menu, _, _| grid_menu(menu, panel.clone(), set_ix, None)),
            )
            .child(
                Button::new("export-menu")
                    .small()
                    .ghost()
                    .icon(IconName::Download)
                    .label("Export")
                    .dropdown_menu(move |mut menu, _, _| {
                        for f in Format::ALL {
                            let panel = export_panel.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{f} (.{})…", f.extension())).on_click(
                                    move |_, window, cx| {
                                        panel
                                            .update(cx, |p, cx| p.export(set_ix, f, window, cx))
                                            .ok();
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("value-viewer")
                    .small()
                    .ghost()
                    .icon(IconName::PanelRight)
                    .label("Value")
                    .selected(self.show_value)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_value = !this.show_value;
                        this.update_viewer(set_ix, window, cx);
                    })),
            )
    }

    fn toggle_server_mode(&mut self, set_ix: usize, cx: &mut Context<Self>) {
        let Some(set) = self.sets.get_mut(set_ix) else {
            return;
        };
        set.server_mode = !set.server_mode;
        set.page = 0;
        if set.server_mode {
            let sql = tabula_sql::rewrite_query(
                self.dialect,
                &set.base_sql,
                &[],
                None,
                Some(set.page_size),
                Some(0),
            );
            cx.emit(ResultsEvent::ReloadServer { set_ix, sql });
        }
        cx.notify();
    }

    fn set_page(&mut self, set_ix: usize, page: usize, cx: &mut Context<Self>) {
        let Some(set) = self.sets.get_mut(set_ix) else {
            return;
        };
        if !set.server_mode {
            return;
        }
        set.page = page;
        let offset = page * set.page_size;
        let sql = tabula_sql::rewrite_query(
            self.dialect,
            &set.base_sql,
            &[],
            None,
            Some(set.page_size),
            Some(offset),
        );
        cx.emit(ResultsEvent::ReloadServer { set_ix, sql });
        cx.notify();
    }

    fn render_edit_controls(&self, set_ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let set = &self.sets[set_ix];
        let muted = cx.theme().muted_foreground;
        match &set.edit {
            Editability::Loading => div().into_any_element(),
            Editability::Resolving(_) => div()
                .text_xs()
                .text_color(muted)
                .child("checking whether rows are editable…")
                .into_any_element(),
            Editability::ReadOnly(reason) => div()
                .id("read-only")
                .text_xs()
                .text_color(muted)
                .child("Read-only")
                .tooltip({
                    let reason = reason.clone();
                    move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(format!(
                            "Rows cannot be edited: {reason}"
                        ))
                        .build(window, cx)
                    }
                })
                .into_any_element(),
            Editability::Editable(target) => {
                let pending = set.table.read(cx).delegate().pending.count();
                let busy = self.saving;
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .mr_1()
                            .child(format!("editing {}", target.table)),
                    )
                    .child(
                        Button::new("add-row")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Plus)
                            .tooltip("Add row")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_row(set_ix, window, cx)
                            })),
                    )
                    .child(
                        Button::new("delete-row")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip("Delete / restore the selected row")
                            .disabled(busy)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.delete_selected(set_ix, cx)),
                            ),
                    )
                    .child(
                        Button::new("set-null")
                            .xsmall()
                            .ghost()
                            .label("NULL")
                            .tooltip("Set the selected cell to NULL")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_null(set_ix, window, cx)
                            })),
                    )
                    .when(pending > 0, |this| {
                        this.child(
                            Button::new("revert-edits")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Undo2)
                                .tooltip("Revert all staged changes")
                                .disabled(busy)
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.revert_all(set_ix, cx)),
                                ),
                        )
                        .child(
                            Button::new("preview-edits")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Eye)
                                .tooltip("Preview the SQL")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.preview(set_ix, window, cx)
                                })),
                        )
                        .child(
                            Button::new("submit-edits")
                                .xsmall()
                                .primary()
                                .icon(IconName::Check)
                                .label(if busy {
                                    "Saving…".to_string()
                                } else {
                                    format!("Submit ({pending})")
                                })
                                .tooltip("Save the changes (Ctrl+S)")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.submit(set_ix, window, cx)
                                })),
                        )
                    })
                    .child(div().w_px().h_4().mx_1().bg(cx.theme().border))
                    .into_any_element()
            }
        }
    }

    fn render_grid(&self, set_ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let set = &self.sets[set_ix];
        let chips = self.render_filter_chips(set_ix, cx);
        let cell_menu = self.cell_menu.as_ref().map(|(menu, position, _)| {
            deferred(
                anchored()
                    .position(*position)
                    .snap_to_window_with_margin(px(8.))
                    .child(menu.clone()),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY)
        });
        v_flex()
            .size_full()
            .children(cell_menu)
            .child(self.render_grid_toolbar(set_ix, cx))
            .children(chips)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .key_context("ResultGrid")
                            // Capture phase: the cell stops the press before it
                            // bubbles back up here.
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, _, _| {
                                    if event.button == MouseButton::Right {
                                        this.right_press = Some(event.position);
                                    }
                                },
                            ))
                            .on_action(cx.listener(move |this, _: &CopySelection, window, cx| {
                                this.copy_selection(set_ix, window, cx);
                            }))
                            .on_action(cx.listener(move |this, _: &EditCell, window, cx| {
                                this.edit_selected(set_ix, window, cx);
                            }))
                            .on_action(cx.listener(move |this, _: &CancelCellEdit, window, cx| {
                                this.cancel_edit(set_ix, window, cx);
                            }))
                            .on_action(cx.listener(move |this, _: &SubmitEdits, window, cx| {
                                this.submit(set_ix, window, cx);
                            }))
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(DataTable::new(&set.table).stripe(true).bordered(false)),
                    )
                    .when(self.show_value, |this| {
                        this.child(
                            v_flex()
                                .w(px(340.))
                                .h_full()
                                .flex_shrink_0()
                                .border_l_1()
                                .border_color(cx.theme().border)
                                .child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(self.viewer_title.clone()),
                                )
                                .child(
                                    div().flex_1().min_h_0().child(
                                        Editor::new(&self.viewer)
                                            .bordered(false)
                                            .readonly(true)
                                            .h_full(),
                                    ),
                                ),
                        )
                    }),
            )
    }

    fn render_log(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .id("output-log")
            .size_full()
            .overflow_y_scroll()
            .p_2()
            .gap_1()
            .font_family("monospace")
            .text_sm()
            .when(self.log.is_empty(), |this| {
                this.child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child("Ctrl+Enter runs the statement at the cursor, Ctrl+Shift+Enter the whole script."),
                )
            })
            .children(self.log.iter().map(|entry| {
                let (status, color): (String, Hsla) = match &entry.status {
                    LogStatus::Running => ("running…".into(), theme.muted_foreground),
                    LogStatus::Rows { count, elapsed } => {
                        (format!("{count} rows in {}", format_ms(elapsed.as_millis() as u64)), theme.success)
                    }
                    LogStatus::Affected { count, elapsed } => (
                        format!("{count} rows affected in {}", format_ms(elapsed.as_millis() as u64)),
                        theme.success,
                    ),
                    LogStatus::Failed(msg) => (msg.clone(), theme.danger),
                    LogStatus::Cancelled => ("cancelled".into(), theme.warning),
                    LogStatus::Info => (String::new(), theme.muted_foreground),
                };
                let is_info = matches!(entry.status, LogStatus::Info);
                v_flex()
                    .child(
                        div()
                            .when(is_info, |this| this.text_color(theme.muted_foreground))
                            .child(entry.text.clone()),
                    )
                    .when(!status.is_empty(), |this| this.child(div().pl_4().text_color(color).child(status)))
            }))
    }
}

/// Stage a value for a cell of an existing or new row.
fn stage(d: &mut ResultDelegate, row: RowRef, col: usize, value: Option<String>) {
    match row {
        RowRef::Data(ix) => {
            let original = d.data.data_row(ix)[col].clone();
            d.pending.set_cell(ix, col, value, &original);
        }
        RowRef::New(i) => {
            if let Some(cells) = d.pending.inserts.get_mut(i) {
                // Confirming an untouched empty cell keeps the database default.
                if cells[col].is_none() && value.as_deref() == Some("") {
                    return;
                }
                cells[col] = Some(value);
            }
        }
    }
}

/// A staged value as shown after saving when the database did not return
/// the row.
fn typed_value(v: &Option<String>) -> Value {
    match v {
        None => Value::Null,
        Some(text) => Value::Text(text.clone()),
    }
}

/// Milliseconds for display; sub-millisecond runs show as "< 1 ms".
pub fn format_ms(ms: u64) -> String {
    if ms == 0 {
        "< 1 ms".into()
    } else {
        format!("{ms} ms")
    }
}

fn notify(cx: &mut AsyncWindowContext, note: Notification) {
    cx.update(|window, cx| window.push_notification(note, cx))
        .ok();
}

/// A value as copied to the clipboard: no "NULL" placeholder, bytes as hex.
fn raw_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bytes(b) if b.is_empty() => String::new(),
        Value::Bytes(b) => format!(
            "0x{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ),
        v => v.display().into_owned(),
    }
}

/// A value as shown in the viewer: pretty JSON, hex dump for bytes.
fn viewer_text(v: &Value) -> String {
    match v {
        Value::Json(j) => serde_json::from_str::<serde_json::Value>(j)
            .and_then(|parsed| serde_json::to_string_pretty(&parsed))
            .unwrap_or_else(|_| j.clone()),
        Value::Bytes(b) => hex_dump(b),
        v => v.display().into_owned(),
    }
}

/// Classic 16-bytes-per-line hex dump with an ASCII column.
fn hex_dump(bytes: &[u8]) -> String {
    const MAX: usize = 64 * 1024;
    let mut out = String::new();
    for (i, chunk) in bytes[..bytes.len().min(MAX)].chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        out.push_str(&format!("{:08x}  {:<47}  {ascii}\n", i * 16, hex.join(" ")));
    }
    if bytes.len() > MAX {
        out.push_str(&format!("… {} more bytes\n", bytes.len() - MAX));
    }
    out
}

/// Put "(line L, column C)" right after the first line of an error, before
/// any `Detail:` / `Hint:` lines.
fn with_location(message: &str, location: Option<&str>) -> String {
    let Some(loc) = location else {
        return message.to_owned();
    };
    match message.split_once('\n') {
        Some((first, rest)) => format!("{first} ({loc})\n{rest}"),
        None => format!("{message} ({loc})"),
    }
}

/// First line of a statement, shortened for the log.
fn preview(sql: &str) -> String {
    const MAX: usize = 120;
    let one_line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > MAX {
        let cut: String = one_line.chars().take(MAX).collect();
        format!("{cut}…")
    } else {
        one_line
    }
}

impl Render for ResultsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let summary: SharedString = match self.active {
            0 => {
                let failed = self
                    .log
                    .iter()
                    .filter(|e| matches!(e.status, LogStatus::Failed(_)))
                    .count();
                if self.statement_count == 0 {
                    "Ready".into()
                } else if failed > 0 {
                    format!("{} statements, {failed} failed", self.statement_count).into()
                } else {
                    format!("{} statements", self.statement_count).into()
                }
            }
            n => self.sets[n - 1]
                .summary
                .clone()
                .unwrap_or_else(|| "Running…".into()),
        };

        v_flex()
            .size_full()
            .child(self.render_tabs(cx))
            .child(div().flex_1().min_h_0().map(|this| match self.active {
                0 => this.child(self.render_log(cx)).into_any_element(),
                n => this.child(self.render_grid(n - 1, cx)).into_any_element(),
            }))
            .child(
                div()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(summary),
            )
    }
}

#[cfg(test)]
mod tests {
    use tabula_core::Value;

    use super::{hex_dump, preview, raw_text, viewer_text, with_location};

    #[test]
    fn location_goes_after_the_first_line() {
        assert_eq!(
            with_location("bad", Some("line 1, column 2")),
            "bad (line 1, column 2)"
        );
        assert_eq!(
            with_location("bad\nHint: x", Some("line 3, column 1")),
            "bad (line 3, column 1)\nHint: x"
        );
        assert_eq!(with_location("bad", None), "bad");
    }

    #[test]
    fn previews_are_single_line_and_short() {
        assert_eq!(
            preview("SELECT *\n  FROM t\n WHERE x"),
            "SELECT * FROM t WHERE x"
        );
        let long = "x".repeat(200);
        assert_eq!(preview(&long).chars().count(), 121);
    }

    #[test]
    fn clipboard_and_viewer_text() {
        assert_eq!(raw_text(&Value::Null), "");
        assert_eq!(raw_text(&Value::Bytes(vec![0xab, 0x01])), "0xab01");
        assert_eq!(
            viewer_text(&Value::Json("{\"a\":1}".into())),
            "{\n  \"a\": 1\n}"
        );
        assert_eq!(
            hex_dump(b"Hello, world!\x00\x01\x02\x03"),
            "00000000  48 65 6c 6c 6f 2c 20 77 6f 72 6c 64 21 00 01 02  Hello, world!...\n\
             00000010  03                                               .\n"
        );
    }
}
