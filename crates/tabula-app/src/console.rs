//! A console tab: SQL editor + results, with its own database session (so
//! transactions are per tab), statement splitting, confirmations and
//! transaction control.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::HistoryEntry;
use tabula_core::{CancelHandle, Connection, Environment, Error, QueryEvent, Row, Value};
use tabula_sql::{Dialect, StatementKind, TxControl};

use gpui_kit::component::select::{Select, SelectEvent, SelectState};

use crate::completion::{CompletionTarget, SqlCompletion};
use crate::connection_manager::Choice;
use crate::connections::Source;
use crate::databases::Databases;
use crate::edit::{Change, ChangeKind, EditTarget};
use crate::history::QueryHistory;
use crate::inspections::SqlCodeActions;
use crate::metadata::dialect_of;
use crate::results::{ResultsEvent, ResultsPanel};
use crate::runtime;
use crate::settings::settings;

/// Rows per batch streamed from the driver to the grid.
const BATCH_SIZE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxMode {
    /// Every statement commits on its own.
    Auto,
    /// The first statement opens a transaction; Commit / Rollback end it.
    Manual,
}

pub enum ConsoleEvent {
    /// The SQL text changed (for autosave).
    TextChanged,
    /// The console switched to another database.
    DatabaseChanged,
    /// Run `sql` in a new console named `title`, on `database`.
    OpenQuery {
        title: String,
        sql: String,
        database: Option<String>,
    },
    /// Put `sql` in a new console on `database`, without running it.
    OpenInConsole {
        sql: String,
        database: Option<String>,
    },
    /// Export every row of `sql` (re-run on `database`) to a file.
    ExportAll {
        sql: String,
        table: Option<String>,
        database: Option<String>,
    },
}

/// One statement to execute, with where it came from in the editor.
#[derive(Clone)]
struct Planned {
    sql: String,
    /// Byte offset of the statement in the editor text, if it came from there.
    offset: Option<usize>,
    kind: StatementKind,
    /// Runs after the others even when one of them failed (e.g. the
    /// ROLLBACK that undoes an EXPLAIN ANALYZE).
    cleanup: bool,
    /// Bind values for the placeholders of `sql` (in order).
    bind: Vec<Value>,
}

struct Running {
    stop: Arc<AtomicBool>,
    /// When the user pressed Cancel; after [`FORCE_STOP_AFTER`] the toolbar
    /// offers Force stop.
    cancel_requested: Option<Instant>,
    _task: Task<()>,
}

/// How often an open transaction redraws its age badge and checks that the
/// server has not closed the session.
const TX_HEARTBEAT: Duration = Duration::from_secs(5);
/// How long a cancel may take before the toolbar offers Force stop.
const FORCE_STOP_AFTER: Duration = Duration::from_secs(3);

pub struct ConsoleTab {
    pub title: SharedString,
    /// `schema.table` this console was opened for from the explorer.
    pub table: Option<String>,
    /// `ConnectionConfig::identity` of the connection the data view was
    /// loaded from; a restored data view reloads by itself only there.
    pub connection: Option<String>,
    /// A restored data view not loaded yet (it waits for its connection).
    awaiting_reload: bool,
    editor: Entity<EditorState>,
    results: Entity<ResultsPanel>,
    /// Data source this console talks to (password included, memory only).
    source: Option<Arc<Source>>,
    history: Entity<QueryHistory>,
    databases: Entity<Databases>,
    /// Database this console works in; `None` = the connection's default.
    database: Option<String>,
    db_select: Entity<SelectState<Vec<Choice<String>>>>,
    completion: Rc<RefCell<CompletionTarget>>,
    session: Option<Arc<dyn Connection>>,
    cancel: Option<Arc<dyn CancelHandle>>,
    tx_mode: TxMode,
    in_transaction: bool,
    /// Reload the data view once the running ROLLBACK finishes, so the grid
    /// stops showing values the database no longer has.
    reload_after_run: bool,
    /// Change-log entries of the open transaction: written on COMMIT,
    /// dropped on ROLLBACK.
    uncommitted_changes: Vec<HistoryEntry>,
    running: Option<Running>,
    /// Counting affected rows before a Production confirmation (single flight).
    counting: bool,
    /// When the open transaction started (for the toolbar badge and the
    /// long-transaction warning).
    tx_since: Option<Instant>,
    /// The long-transaction warning was shown for the open transaction.
    tx_warned: bool,
    /// Redraws the transaction badge while a transaction is open.
    tx_ticker: Option<Task<()>>,
    /// Debounced re-inspection after an edit.
    inspect_task: Option<Task<()>>,
    /// Last values given for query parameters, by name.
    param_values: HashMap<String, String>,
    /// Set when the tab shows a table's data instead of an SQL editor.
    table_view: Option<TableView>,
    _subscriptions: Vec<Subscription>,
}

/// A table opened from the explorer: the grid fills the tab, a toolbar
/// filters and sorts it, and the SQL behind it is hidden unless asked for.
struct TableView {
    schema: String,
    table: String,
    condition: Entity<InputState>,
    order: Entity<InputState>,
    show_sql: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ConsoleEvent> for ConsoleTab {}

impl ConsoleTab {
    pub fn new(
        title: impl Into<SharedString>,
        text: &str,
        database: Option<String>,
        databases: Entity<Databases>,
        history: Entity<QueryHistory>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = text.to_owned();
        let metadata = databases.read(cx).default_metadata();
        let completion = Rc::new(RefCell::new(CompletionTarget {
            metadata: metadata.clone(),
            default_schema: None,
        }));
        let db_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let prefs = settings(cx).clone();
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language("sql")
                .line_number(prefs.editor.line_numbers)
                .soft_wrap(prefs.editor.soft_wrap)
                .default_value(text);
            editor.lsp_mut().completion_provider =
                Some(Rc::new(SqlCompletion::new(completion.clone())));
            editor
                .lsp_mut()
                .code_action_providers
                .push(Rc::new(SqlCodeActions::new(completion.clone())));
            // Paint the characters that actually matched (matching is not
            // only by prefix).
            editor.lsp_mut().set_completion_highlighter(Rc::new(
                gpui_kit::component::input::highlight_characters,
            ));
            editor
        });
        let results = cx.new(|cx| ResultsPanel::new(metadata.clone(), window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &db_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(db)) = event {
                        this.set_database(Some(db.clone()), window, cx);
                    }
                },
            ),
            cx.observe_in(&databases, window, |this, _, window, cx| {
                this.sync_database_picker(window, cx);
            }),
            cx.subscribe_in(
                &results,
                window,
                |this, _, event: &ResultsEvent, window, cx| match event {
                    ResultsEvent::Submit {
                        set_ix,
                        table,
                        target,
                        changes,
                    } => {
                        this.save_edits(
                            *set_ix,
                            table.clone(),
                            target.clone(),
                            changes.clone(),
                            window,
                            cx,
                        );
                    }
                    ResultsEvent::OpenQuery { title, sql } => {
                        cx.emit(ConsoleEvent::OpenQuery {
                            title: title.clone(),
                            sql: sql.clone(),
                            database: this.database.clone(),
                        });
                    }
                    ResultsEvent::ExportAll { sql, table } => {
                        cx.emit(ConsoleEvent::ExportAll {
                            sql: sql.clone(),
                            table: table.clone(),
                            database: this.database.clone(),
                        });
                    }
                    ResultsEvent::ReloadServer { sql, count_sql } => {
                        let dialect = this.dialect();
                        let plan = std::iter::once(sql.clone())
                            .chain(count_sql.clone())
                            .map(|sql| Planned {
                                kind: tabula_sql::analyze(&sql, dialect).kind,
                                cleanup: false,
                                bind: Vec::new(),
                                sql,
                                offset: None,
                            })
                            .collect();
                        this.execute(plan, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &editor,
                window,
                // Ctrl+Enter / Ctrl+Shift+Enter are the workspace's
                // RunStatement / RunScript key bindings; handling the
                // editor's PressEnter too would run everything twice.
                |this, _, event: &InputEvent, _, cx| {
                    if let InputEvent::Change = event {
                        this.schedule_inspect(cx);
                        cx.emit(ConsoleEvent::TextChanged);
                    }
                },
            ),
        ];
        let mut this = Self {
            title: title.into(),
            table: None,
            connection: None,
            awaiting_reload: false,
            editor,
            results,
            source: None,
            history,
            databases,
            database,
            db_select,
            completion,
            session: None,
            counting: false,
            cancel: None,
            tx_mode: if prefs.query.manual_transactions {
                TxMode::Manual
            } else {
                TxMode::Auto
            },
            in_transaction: false,
            reload_after_run: false,
            uncommitted_changes: Vec::new(),
            running: None,
            tx_since: None,
            tx_warned: false,
            tx_ticker: None,
            inspect_task: None,
            param_values: HashMap::new(),
            table_view: None,
            _subscriptions: subscriptions,
        };
        this.schedule_inspect(cx);
        // Consoles opened after the database list loaded get no change
        // notification: fill the picker now.
        this.sync_database_picker(window, cx);
        this
    }

    /// Show this tab as the data view of `schema.table`, filtered by
    /// `condition` and sorted by `order` (as typed in its toolbar).
    pub fn set_table_view(
        &mut self,
        schema: &str,
        table: &str,
        condition: &str,
        order: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input =
            |placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<Self>| {
                let value = value.to_owned();
                let placeholder = placeholder.to_owned();
                cx.new(|cx| {
                    let mut state = InputState::new(window, cx).placeholder(placeholder);
                    state.set_value(value, window, cx);
                    state
                })
            };
        let condition = input(
            "WHERE  e.g. total > 100 AND status = 'paid'",
            condition,
            window,
            cx,
        );
        let order = input("ORDER BY  e.g. id DESC", order, window, cx);
        let on_enter = |this: &mut Self,
                        _: &Entity<InputState>,
                        e: &InputEvent,
                        window: &mut Window,
                        cx: &mut Context<Self>| {
            if let InputEvent::PressEnter { .. } = e {
                this.refresh_table(window, cx);
                cx.emit(ConsoleEvent::TextChanged); // the filter is saved with the tab
            }
        };
        let subscriptions = vec![
            cx.subscribe_in(&condition, window, on_enter),
            cx.subscribe_in(&order, window, on_enter),
        ];
        self.table = Some(format!("{schema}.{table}"));
        self.table_view = Some(TableView {
            schema: schema.to_owned(),
            table: table.to_owned(),
            condition,
            order,
            show_sql: false,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// Whether the tab is a table's data view.
    pub fn is_table_view(&self) -> bool {
        self.table_view.is_some()
    }

    /// The data view's condition and order, as typed.
    pub fn table_filters(&self, cx: &App) -> Option<(String, String)> {
        self.table_view.as_ref().map(|v| {
            (
                v.condition.read(cx).value().to_string(),
                v.order.read(cx).value().to_string(),
            )
        })
    }

    /// The query behind the data view.
    fn table_sql(&self, cx: &App) -> Option<String> {
        let v = self.table_view.as_ref()?;
        Some(tabula_sql::table_view_query(
            self.dialect(),
            Some(&v.schema),
            &v.table,
            v.condition.read(cx).value().as_ref(),
            v.order.read(cx).value().as_ref(),
            Some(settings(cx).query.open_table_limit as usize),
        ))
    }

    /// Reload the data view with its current condition and order.
    pub fn refresh_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sql) = self.table_sql(cx) else {
            return;
        };
        let text = format!("{sql};\n");
        self.editor
            .update(cx, |e, cx| e.set_value(text, window, cx));
        self.stamp_connection(cx);
        self.awaiting_reload = false;
        self.run_sql(sql, window, cx);
    }

    /// Whether a restored data view may reload by itself on the connection
    /// `identity`: only on the one it was loaded from. A tab saved without
    /// one (older versions) waits for Refresh rather than guess.
    /// Whether this data view still has to load its rows (never loaded, or
    /// restored and waiting for its own connection).
    pub fn needs_reload(&self, cx: &App) -> bool {
        self.is_table_view() && (self.awaiting_reload || !self.has_results(cx))
    }

    pub fn reloads_on(&self, identity: &str) -> bool {
        self.connection.as_deref() == Some(identity)
    }

    /// Remember the connection the results come from (saved with the tab).
    fn stamp_connection(&mut self, cx: &mut Context<Self>) {
        let Some(source) = &self.source else {
            return;
        };
        let identity = Some(source.identity());
        if self.connection != identity {
            self.connection = identity;
            cx.emit(ConsoleEvent::TextChanged);
        }
    }

    /// Whether the tab shows rows from a connection other than `identity`
    /// (a data view, or a console with results).
    pub fn shows_other_connection(&self, identity: &str, cx: &App) -> bool {
        !self.reloads_on(identity) && (self.is_table_view() || self.has_results(cx))
    }

    /// Drop rows that came from another connection, so they cannot be read
    /// or edited as if they came from this one, and say why.
    pub fn note_other_connection(&mut self, cx: &mut Context<Self>) {
        self.results.update(cx, |r, cx| r.clear(cx));
        let message = if let Some(table) = self.table.clone() {
            self.awaiting_reload = true;
            format!(
                "{table} was opened on another connection, so it was not reloaded here. \
                 Press Refresh to load it from this connection."
            )
        } else {
            "The results came from another connection and were cleared. \
             Run the statements again to get them from this connection."
                .to_owned()
        };
        self.results.update(cx, |r, cx| r.info(message, cx));
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    /// Re-read editor settings (line numbers, wrapping).
    pub fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = settings(cx).editor.clone();
        self.editor.update(cx, |e, cx| {
            e.set_line_number(editor.line_numbers, window, cx);
            e.set_soft_wrap(editor.soft_wrap, window, cx);
        });
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    /// Put `sql` at the cursor (replacing the selection) on its own line, and
    /// select it so Run executes exactly that.
    pub fn insert_statement(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let cursor = e.selected_range().start.min(text.len());
            let mut snippet = String::new();
            // End the statement before the cursor, so the two do not run as one.
            let before = text[..cursor].trim_end();
            if !before.is_empty() && !before.ends_with(';') && before.len() == cursor {
                snippet.push(';');
            }
            if cursor > 0 && !text[..cursor].ends_with('\n') {
                snippet.push('\n');
            }
            let start = cursor + snippet.len();
            snippet.push_str(sql.trim_end());
            if !sql.trim_end().ends_with(';') {
                snippet.push(';');
            }
            let end = cursor + snippet.len();
            snippet.push('\n');
            e.replace(snippet, window, cx);
            e.set_selected_range(start..end, cx);
            e.focus(window, cx);
        });
        cx.emit(ConsoleEvent::TextChanged);
    }

    /// Point the console at a data source (or none). Any open session is
    /// closed, which rolls back an uncommitted transaction.
    pub fn set_source(&mut self, source: Option<Arc<Source>>, cx: &mut Context<Self>) {
        self.running = None;
        self.session = None;
        self.cancel = None;
        self.in_transaction = false;
        self.end_transaction(false, cx);
        // Another connection: its databases are not ours.
        let same = match (&self.source, &source) {
            (Some(a), Some(b)) => a.id == b.id && !a.id.is_empty(),
            _ => true,
        };
        if !same
            || source
                .as_ref()
                .is_some_and(|s| s.kind == tabula_core::DriverKind::Sqlite)
        {
            self.database = None;
        }
        self.source = source;
        // Production: writes wait for an explicit Commit, so they can be
        // rolled back.
        if self
            .source
            .as_ref()
            .is_some_and(|s| s.environment == Environment::Production)
        {
            self.tx_mode = TxMode::Manual;
        }
        let dialect = self.dialect();
        let read_only = self.source.as_ref().is_some_and(|s| s.read_only);
        self.results
            .update(cx, |r, _| r.set_source_info(dialect, read_only));
        self.bind_database(cx);
        cx.notify();
    }

    /// Database this console uses (`None`: the connection's default).
    pub fn database(&self) -> Option<String> {
        self.database.clone()
    }

    /// The database shown to the user (explicit or the default).
    pub fn effective_database(&self, cx: &App) -> Option<String> {
        self.database
            .clone()
            .or_else(|| self.databases.read(cx).default_name().map(str::to_owned))
    }

    /// Whether this console works in `database` (the explorer opens tables
    /// in a console of the right database).
    pub fn uses_database(&self, database: Option<&str>, cx: &App) -> bool {
        database.is_none() || self.effective_database(cx).as_deref() == database
    }

    /// Whether this console was opened for `table_key` in `database`.
    pub fn opened_for(&self, database: Option<&str>, table_key: &str, cx: &App) -> bool {
        self.table.as_deref() == Some(table_key) && self.uses_database(database, cx)
    }

    /// Whether any statement output is shown.
    pub fn has_results(&self, cx: &App) -> bool {
        self.results.read(cx).has_results()
    }

    /// Point completion and result editing at the current database's metadata.
    fn bind_database(&mut self, cx: &mut Context<Self>) {
        let database = self.database.clone();
        let metadata = if self.source.is_some() {
            self.databases
                .update(cx, |d, cx| d.metadata(database.as_deref(), cx))
        } else {
            self.databases.read(cx).default_metadata()
        };
        // MySQL databases are schemas of one shared catalog.
        let default_schema = database.filter(|_| {
            self.source.as_ref().map(|s| s.kind) == Some(tabula_core::DriverKind::MySql)
        });
        *self.completion.borrow_mut() = CompletionTarget {
            metadata: metadata.clone(),
            default_schema: default_schema.clone(),
        };
        self.results
            .update(cx, |r, cx| r.set_metadata(metadata, default_schema, cx));
    }

    /// Switch database: the session is closed and reopened on the next run.
    pub fn set_database(
        &mut self,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default = self.databases.read(cx).default_name().map(str::to_owned);
        let database = database.filter(|d| Some(d) != default.as_ref());
        if database == self.database {
            return;
        }
        if self.in_transaction || self.running.is_some() {
            window.push_notification(
                Notification::warning(
                    "Finish the running statement and commit or roll back before switching database.",
                ),
                cx,
            );
            self.sync_database_picker(window, cx);
            return;
        }
        self.session = None;
        self.cancel = None;
        self.database = database;
        self.bind_database(cx);
        self.sync_database_picker(window, cx);
        self.results.update(cx, |r, cx| {
            let name = self.database.clone().or(default).unwrap_or_default();
            r.info(format!("Using database {name}"), cx)
        });
        cx.emit(ConsoleEvent::TextChanged); // saved with the console
        cx.emit(ConsoleEvent::DatabaseChanged);
        cx.notify();
    }

    /// Refresh the database picker's choices and selection.
    fn sync_database_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names = self.databases.read(cx).names().to_vec();
        let current = self.effective_database(cx);
        let items: Vec<Choice<String>> = names
            .iter()
            .map(|n| Choice::new(n.clone(), n.clone()))
            .collect();
        self.db_select.update(cx, |s, cx| {
            s.set_items(items, window, cx);
            if let Some(current) = &current {
                s.set_selected_value(current, window, cx);
            }
        });
        cx.notify();
    }

    fn dialect(&self) -> Dialect {
        dialect_of(self.source.as_ref().map(|s| s.kind))
    }

    /// Run the selection, or the statement under the cursor.
    pub fn run_statement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.dismiss_lsp_overlays(cx));
        let dialect = self.dialect();
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let selection = editor.selected_range();
        // Only worth a question when the selection is the whole intent: a
        // cut-off UPDATE/DELETE is exactly the accident to stop.
        let cut = if selection.is_empty() || !settings(cx).query.confirm_dangerous {
            Vec::new()
        } else {
            tabula_sql::partial_selection_warnings(&text, selection.clone(), dialect)
                .into_iter()
                .map(|w| format!("• {w}"))
                .collect()
        };
        let statements = if selection.is_empty() {
            tabula_sql::statement_at(&text, editor.cursor(), dialect)
                .into_iter()
                .collect()
        } else {
            let selected = &text[selection.clone()];
            tabula_sql::split(selected, dialect)
                .into_iter()
                .map(|mut s| {
                    s.range = s.range.start + selection.start..s.range.end + selection.start;
                    s
                })
                .collect()
        };
        self.run_statements(statements, cut, window, cx);
    }

    /// Rename the alias or CTE under the cursor across its statement.
    pub fn rename_symbol(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlays(cx);
        let dialect = self.dialect();
        let (sql, offset) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.cursor())
        };
        let current = match tabula_sql::resolve_target_at(&sql, offset, dialect) {
            Some(tabula_sql::NavigationTarget::Alias { name, .. }) => name,
            Some(tabula_sql::NavigationTarget::Table { table, .. })
                if tabula_sql::rename_alias_or_cte(&sql, offset, "__probe__", dialect)
                    .is_some() =>
            {
                table // a CTE name
            }
            _ => {
                window.push_notification(
                    gpui_kit::component::notification::Notification::warning(
                        "Put the cursor on a table alias or a CTE name to rename it.",
                    ),
                    cx,
                );
                return;
            }
        };
        let input = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).default_value(current.clone())
        });
        let editor = self.editor.clone();
        let apply = move |input: &Entity<gpui_kit::component::input::InputState>,
                          window: &mut Window,
                          cx: &mut App| {
            let new_name = input.read(cx).value().trim().to_string();
            if new_name.is_empty() {
                return;
            }
            let renamed = tabula_sql::rename_alias_or_cte(&sql, offset, &new_name, dialect);
            if let Some(renamed) = renamed {
                editor.update(cx, |e, cx| e.replace_all(renamed, window, cx));
            }
            window.close_dialog(cx);
        };
        let field = input.clone();
        let focus = field.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let ok_input = field.clone();
            let apply = apply.clone();
            dialog
                .title(format!("Rename “{current}”"))
                .w(px(380.))
                .child(gpui_kit::component::input::Input::new(&field).small())
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("rename-ok")
                            .small()
                            .primary()
                            .label("Rename")
                            .on_click(move |_, window, cx| apply(&ok_input, window, cx)),
                    ),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |i, cx| i.focus(window, cx));
        });
    }

    /// Re-run the inspections shortly after the last keystroke.
    fn schedule_inspect(&mut self, cx: &mut Context<Self>) {
        self.inspect_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
            this.update(cx, |this, cx| {
                let (editor, target) = (this.editor.clone(), this.completion.clone());
                crate::inspections::refresh_diagnostics(&editor, &target, cx);
            })
            .ok();
        }));
    }

    /// Close the editor's completion / code-action popups (before a dialog).
    pub fn dismiss_overlays(&self, cx: &mut App) {
        self.editor.update(cx, |e, cx| e.dismiss_lsp_overlays(cx));
    }

    /// The selection, or the statement under the cursor.
    pub fn current_statement(&self, cx: &App) -> Option<String> {
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let selection = editor.selected_range();
        if !selection.is_empty() {
            return Some(text[selection].trim().to_owned()).filter(|s| !s.is_empty());
        }
        tabula_sql::statement_at(&text, editor.cursor(), self.dialect())
            .map(|s| s.text.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Run every statement in the editor.
    pub fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.dismiss_lsp_overlays(cx));
        let text = self.text(cx);
        let statements = tabula_sql::split(&text, self.dialect());
        self.run_statements(statements, Vec::new(), window, cx);
    }

    /// Format the selected SQL or the entire editor buffer.
    pub fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.dialect();
        let opts = tabula_sql::FormatOptions::default();
        self.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let sel = e.selected_range();
            // `replace_all` / `replace` keep the edit in the undo history.
            if sel.is_empty() {
                let formatted = tabula_sql::format_sql(&text, dialect, &opts);
                if formatted != text {
                    e.replace_all(formatted, window, cx);
                }
            } else {
                let formatted = tabula_sql::format_sql(&text[sel.clone()], dialect, &opts);
                if formatted != text[sel] {
                    e.replace(formatted, window, cx);
                }
            }
        });
    }

    /// Run EXPLAIN on the statement under the cursor.
    pub fn explain_statement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.explain(false, window, cx);
    }

    /// EXPLAIN ANALYZE: PostgreSQL runs the statement inside a transaction
    /// (or savepoint) that is always rolled back.
    pub fn explain_analyze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.explain(true, window, cx);
    }

    fn explain(&mut self, analyze: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.dialect();
        let driver_kind = match dialect {
            tabula_sql::Dialect::Postgres | tabula_sql::Dialect::Generic => {
                tabula_core::DriverKind::Postgres
            }
            tabula_sql::Dialect::MySql => tabula_core::DriverKind::MySql,
            tabula_sql::Dialect::Sqlite => tabula_core::DriverKind::Sqlite,
        };
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let cursor = editor.cursor();
        if let Some(stmt) = tabula_sql::statement_at(&text, cursor, dialect) {
            let script = tabula_drivers::explain::explain_script(
                &stmt.text,
                driver_kind,
                tabula_drivers::explain::ExplainOptions {
                    analyze,
                    in_transaction: self.in_transaction,
                },
            );
            let step = |sql: String, cleanup: bool| Planned {
                kind: tabula_sql::analyze(&sql, dialect).kind,
                sql,
                offset: None,
                cleanup,
                bind: Vec::new(),
            };
            let plan: Vec<Planned> = script
                .setup
                .into_iter()
                .map(|s| step(s, false))
                .chain(std::iter::once(step(script.explain, false)))
                .chain(script.cleanup.into_iter().map(|s| step(s, true)))
                .collect();
            self.results.update(cx, |r, _| r.expect_plan(driver_kind));
            self.execute(plan, window, cx);
        }
    }

    /// Run SQL that does not come from the editor (e.g. "open table").
    pub fn run_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let kind = tabula_sql::analyze(&sql, self.dialect()).kind;
        self.execute(
            vec![Planned {
                sql,
                offset: None,
                kind,
                cleanup: false,
                bind: Vec::new(),
            }],
            window,
            cx,
        );
    }

    pub fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_tx_control("COMMIT", window, cx);
    }

    pub fn rollback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_after_run = self.table_view.is_some();
        self.run_tx_control("ROLLBACK", window, cx);
    }

    /// COMMIT / ROLLBACK from the buttons: logged in Output, the result grids
    /// (and any edits staged on them) stay.
    fn run_tx_control(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let kind = tabula_sql::analyze(sql, self.dialect()).kind;
        let plan = vec![Planned {
            sql: sql.to_owned(),
            offset: None,
            kind,
            cleanup: false,
            bind: Vec::new(),
        }];
        self.execute_now(plan, false, window, cx);
    }

    /// Record data changes in the change log, now or when the transaction
    /// they belong to commits.
    fn log_changes(&mut self, entries: Vec<HistoryEntry>, committed: bool, cx: &mut Context<Self>) {
        if committed {
            self.history
                .update(cx, |h, cx| h.record_changes(entries, cx));
        } else {
            self.uncommitted_changes.extend(entries);
        }
    }

    /// The transaction ended: keep its changes in the log only if it
    /// committed.
    fn end_transaction(&mut self, committed: bool, cx: &mut Context<Self>) {
        let entries = std::mem::take(&mut self.uncommitted_changes);
        if committed && !entries.is_empty() {
            self.history
                .update(cx, |h, cx| h.record_changes(entries, cx));
        }
    }

    pub fn set_tx_mode(&mut self, mode: TxMode, cx: &mut Context<Self>) {
        if !self.in_transaction {
            self.tx_mode = mode;
            cx.notify();
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(running) = &mut self.running else {
            return;
        };
        if running.cancel_requested.is_some() {
            return; // already asked; Force stop is next
        }
        running.stop.store(true, Ordering::SeqCst);
        running.cancel_requested = Some(Instant::now());
        // Redraw once the Force stop button is due.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(FORCE_STOP_AFTER + Duration::from_millis(100))
                .await;
            this.update(cx, |_, cx| cx.notify()).ok();
        })
        .detach();
        cx.notify();
        if let Some(cancel) = self.cancel.clone() {
            cx.background_spawn(async move {
                if let Err(e) = runtime::run(async move { cancel.cancel().await }).await {
                    tracing::warn!("cancel failed: {e}");
                }
            })
            .detach();
        }
    }

    /// The cancel did not get through (dead network, stuck server): stop
    /// waiting, drop the session, and end it on the server from a second
    /// connection so no orphaned query keeps running and holding locks.
    pub fn force_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.take().is_none() {
            return;
        }
        let had_transaction = self.in_transaction;
        let cancel = self.cancel.take();
        self.session = None;
        self.in_transaction = false;
        self.end_transaction(false, cx);
        self.results.update(cx, |r, cx| {
            r.finish(cx);
            r.info(
                if had_transaction {
                    "Stopped. The session was closed; its open transaction is rolled back."
                } else {
                    "Stopped. The session was closed; the next run opens a new one."
                },
                cx,
            )
        });
        if let Some(cancel) = cancel {
            cx.spawn_in(window, async move |_, cx| {
                let result = runtime::run(async move { cancel.terminate().await }).await;
                if let Err(e) = result {
                    tracing::warn!("ending the server session: {e}");
                    let message = match e {
                        Error::Unsupported(_) => None,
                        e => Some(format!(
                            "Could not end the query on the server ({e}). It may still be \
                             running: check Server Monitor."
                        )),
                    };
                    if let Some(message) = message {
                        cx.update(|window, cx| {
                            window.push_notification(Notification::warning(message), cx)
                        })
                        .ok();
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Keep the transaction clock in step with `in_transaction`, and warn
    /// once when a transaction has been open long enough to hurt (locks
    /// held, vacuum blocked).
    fn track_transaction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.in_transaction {
            self.tx_since = None;
            self.tx_warned = false;
            self.tx_ticker = None;
            return;
        }
        let since = *self.tx_since.get_or_insert_with(Instant::now);
        if self.tx_ticker.is_none() {
            self.tx_ticker = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(TX_HEARTBEAT).await;
                    // Redraw the age badge, and notice at once when the
                    // server ended the session (idle-in-transaction timeout,
                    // dropped tunnel) instead of at the next run. Passive:
                    // nothing is sent, so the server's idle timer still runs.
                    let alive = this.update_in(cx, |t, window, cx| {
                        let closed = t.running.is_none()
                            && t.session.as_ref().is_some_and(|s| s.is_closed());
                        if !closed {
                            return cx.notify();
                        }
                        let had_transaction = t.in_transaction;
                        t.session_lost(cx);
                        if had_transaction {
                            let target = t
                                .source
                                .as_ref()
                                .map(|s| s.display_name())
                                .unwrap_or_default();
                            window.push_notification(
                                Notification::warning(format!(
                                    "{target} ({}): the server closed the session, so the \
                                     open transaction was rolled back and its changes are \
                                     lost. Run the statements again to redo them.",
                                    t.title
                                ))
                                // Lost work: stay until the user closes it.
                                .autohide(false),
                                cx,
                            );
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }));
        }
        let minutes = settings(cx).query.transaction_warn_minutes;
        if minutes > 0
            && !self.tx_warned
            && self.running.is_none()
            && since.elapsed() >= Duration::from_secs(u64::from(minutes) * 60)
        {
            self.tx_warned = true;
            let target = self
                .source
                .as_ref()
                .map(|s| s.display_name())
                .unwrap_or_default();
            window.push_notification(
                Notification::warning(format!(
                    "A transaction on {target} ({}) has been open for {minutes} min. \
                     It may be holding locks that block other sessions: Commit or Rollback.",
                    self.title
                )),
                cx,
            );
        }
    }

    /// Analyze statements, ask for confirmation when needed, then execute.
    fn run_statements(
        &mut self,
        statements: Vec<tabula_sql::Statement>,
        mut warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.counting || statements.is_empty() {
            return;
        }
        let dialect = self.dialect();
        let production = self
            .source
            .as_ref()
            .is_some_and(|s| s.environment == Environment::Production);

        let (confirm_dangerous, confirm_production) = {
            let q = &settings(cx).query;
            (q.confirm_dangerous, q.confirm_production_writes)
        };
        let production = production && confirm_production;
        let mut plan = Vec::with_capacity(statements.len());
        let mut writes = 0;
        // A cut-off selection counts as dangerous too.
        let mut dangerous = !warnings.is_empty();
        let mut implicit_commit_warned = false;
        let mut implicit_commits = 0;
        for s in statements {
            let analysis = tabula_sql::analyze(&s.text, dialect);
            if let Some(reason) = analysis.danger.as_ref().filter(|_| confirm_dangerous) {
                warnings.push(format!("• {reason}:  {}", one_line(&s.text, 70)));
                dangerous = true;
            }
            if analysis.modifies {
                writes += 1;
            }
            // MySQL commits before and after DDL: Rollback cannot undo it
            // (nor what the open transaction did before it).
            if analysis.implicit_commit {
                implicit_commits += 1;
                if self.in_transaction && !implicit_commit_warned {
                    // The worst case: uncommitted writes the user still
                    // expects to be able to roll back become final.
                    implicit_commit_warned = true;
                    dangerous = true;
                    warnings.push(format!(
                        "• The open transaction is COMMITTED first: its uncommitted changes \
                         become final and Rollback can no longer undo them  ({})",
                        one_line(&s.text, 50)
                    ));
                } else if production || self.tx_mode == TxMode::Manual {
                    warnings.push(format!(
                        "• MySQL commits this immediately; Rollback cannot undo it:  {}",
                        one_line(&s.text, 70)
                    ));
                }
            }
            plan.push(Planned {
                sql: s.text,
                offset: Some(s.range.start),
                kind: analysis.kind,
                cleanup: false,
                bind: Vec::new(),
            });
        }
        if production && writes > 0 {
            warnings.push(format!(
                "• {writes} statement(s) will modify a PRODUCTION database."
            ));
            if implicit_commits > 0 {
                warnings
                    .push("• MySQL commits DDL at once: Rollback will not undo this run.".into());
            } else if self.tx_mode == TxMode::Manual {
                warnings.push(
                    "• They run in a transaction: check the result, then Commit to keep \
                     or Rollback to undo."
                        .into(),
                );
            } else {
                warnings.push(
                    "• Tx: Auto commits each statement at once; switch to Tx: Manual to \
                     be able to roll back."
                        .into(),
                );
            }
        }
        if warnings.is_empty() {
            return self.execute(plan, window, cx);
        }
        // On Production, say how many rows each UPDATE / DELETE will change
        // before asking: "Run?" means little without the number.
        if production && writes > 0 {
            let counts: Vec<(String, String)> = plan
                .iter()
                .filter(|p| param_names(std::slice::from_ref(*p), dialect).is_empty())
                .filter_map(|p| {
                    let sql = tabula_sql::write_target(&p.sql, dialect)?.count_sql()?;
                    Some((sql, one_line(&p.sql, 70)))
                })
                .collect();
            if !counts.is_empty() {
                return self
                    .count_then_confirm(plan, warnings, counts, production, dangerous, window, cx);
            }
        }
        self.confirm_and_execute(plan, warnings, production, dangerous, window, cx);
    }

    /// Count the rows the writes will touch, add the numbers to the
    /// warnings, then confirm. A failed or slow count does not block: the
    /// dialog says the number is unknown.
    #[allow(clippy::too_many_arguments)]
    fn count_then_confirm(
        &mut self,
        plan: Vec<Planned>,
        mut warnings: Vec<String>,
        counts: Vec<(String, String)>,
        production: bool,
        dangerous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source.clone() else {
            return self.confirm_and_execute(plan, warnings, production, dangerous, window, cx);
        };
        if self.counting {
            return;
        }
        self.counting = true;
        self.results.update(cx, |r, cx| {
            r.info("Counting the rows that will change…", cx)
        });
        cx.spawn_in(window, async move |this, cx| {
            let lines = match ensure_session(&this, &source, cx).await {
                Ok(session) => count_rows(session, counts).await,
                Err(e) => {
                    tracing::warn!("counting rows before a write: {e}");
                    vec!["• Rows to change: unknown (could not connect to count them).".into()]
                }
            };
            this.update_in(cx, |this, window, cx| {
                this.counting = false;
                // Numbers first: they are what the user is deciding on.
                warnings.splice(0..0, lines);
                this.confirm_and_execute(plan, warnings, production, dangerous, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn confirm_and_execute(
        &mut self,
        plan: Vec<Planned>,
        warnings: Vec<String>,
        production: bool,
        dangerous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Production and destructive: an Enter out of habit must not be
        // enough, so the connection name has to be typed.
        if production && dangerous {
            let name = self
                .source
                .as_ref()
                .map(|s| s.display_name())
                .unwrap_or_default();
            let this = cx.entity().downgrade();
            let spec = crate::confirm::TypedConfirm {
                title: "Destructive statement on PRODUCTION".into(),
                message: warnings.join("\n"),
                sql: None,
                expected: name,
                ok_label: "Run".into(),
            };
            crate::confirm::confirm_typed(window, cx, spec, move |window, cx| {
                let plan = plan.clone();
                this.update(cx, |console, cx| console.execute(plan, window, cx))
                    .ok();
            });
            return;
        }
        let this = cx.entity().downgrade();
        let title = if production {
            "Run on PRODUCTION?"
        } else {
            "Run dangerous statements?"
        };
        let description = warnings.join("\n");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            let plan = plan.clone();
            alert
                .ok_variant(ButtonVariant::Danger)
                .title(title)
                .description(description.clone())
                .show_cancel(true)
                .ok_text("Run")
                .on_ok(move |_, window, cx| {
                    let plan = plan.clone();
                    this.update(cx, |console, cx| console.execute(plan, window, cx))
                        .ok();
                    true
                })
        });
    }

    /// Run `plan`, first asking whether to drop unsaved grid edits (a new
    /// run replaces the results).
    fn execute(&mut self, plan: Vec<Planned>, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || plan.is_empty() {
            return;
        }
        self.stamp_connection(cx);
        let names = param_names(&plan, self.dialect());
        if !names.is_empty() {
            return self.ask_params(plan, names, window, cx);
        }
        let pending = self.results.read(cx).pending_count(cx);
        if pending == 0 {
            return self.execute_now(plan, true, window, cx);
        }
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            let plan = plan.clone();
            alert
                .ok_variant(ButtonVariant::Danger)
                .title("Discard unsaved changes?")
                .description(format!(
                    "The results have {pending} unsaved change(s). Running a new statement \
                     replaces them."
                ))
                .show_cancel(true)
                .ok_text("Discard and run")
                .on_ok(move |_, window, cx| {
                    let plan = plan.clone();
                    this.update(cx, |c, cx| c.execute_now(plan, true, window, cx))
                        .ok();
                    true
                })
        });
    }

    /// Ask for the values of the query parameters, then run with them bound.
    fn ask_params(
        &mut self,
        plan: Vec<Planned>,
        names: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlays(cx);
        let inputs: Vec<(String, Entity<InputState>)> = names
            .into_iter()
            .map(|name| {
                let last = self.param_values.get(&name).cloned().unwrap_or_default();
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("value  (NULL for null)")
                        .default_value(last)
                });
                (name, input)
            })
            .collect();
        let this = cx.entity().downgrade();
        let dialect = self.dialect();
        let run = {
            let inputs = inputs.clone();
            move |window: &mut Window, cx: &mut App| {
                let values: HashMap<String, String> = inputs
                    .iter()
                    .map(|(n, i)| (n.clone(), i.read(cx).value().to_string()))
                    .collect();
                let bound = bind_plan(plan.clone(), &values, dialect);
                window.close_dialog(cx);
                this.update(cx, |c, cx| {
                    c.param_values.extend(values);
                    c.execute(bound, window, cx);
                })
                .ok();
            }
        };
        let first = inputs.first().map(|(_, i)| i.clone());
        window.open_dialog(cx, move |dialog, _, cx| {
            let run = run.clone();
            dialog
                .title("Query parameters")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_2()
                        .children(inputs.iter().map(|(name, input)| {
                            h_flex()
                                .gap_3()
                                .child(
                                    div()
                                        .w(px(120.))
                                        .text_sm()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .child(name.clone()),
                                )
                                .child(div().flex_1().child(Input::new(input).small()))
                        })),
                )
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("run-with-params")
                            .small()
                            .primary()
                            .label("Run")
                            .on_click(move |_, window, cx| run(window, cx)),
                    ),
                )
        });
        // Focus once: the dialog builder runs on every render.
        if let Some(first) = first {
            window.defer(cx, move |window, cx| {
                first.update(cx, |i, cx| i.focus(window, cx));
            });
        }
    }

    /// Run `plan`; `clear` replaces the previous results first.
    fn execute_now(
        &mut self,
        plan: Vec<Planned>,
        clear: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || plan.is_empty() {
            return;
        }
        let Some(source) = self.source.clone() else {
            self.results.update(cx, |r, cx| {
                r.clear(cx);
                r.fail(
                    &Error::Connect("not connected — pick a connection and press Connect".into()),
                    None,
                    cx,
                );
            });
            return;
        };

        let stop = Arc::new(AtomicBool::new(false));
        let text_snapshot = self.text(cx);
        if clear {
            self.results.update(cx, |r, cx| r.clear(cx));
        }

        let task = cx.spawn_in(window, {
            let stop = stop.clone();
            async move |this, cx| {
                let outcome = run_plan(this.clone(), source, plan, stop, cx).await;
                this.update_in(cx, |this, window, cx| {
                    let reload = std::mem::take(&mut this.reload_after_run) && outcome.is_ok();
                    if let Err((error, offset_in_text)) = outcome {
                        this.report_error(&error, offset_in_text, &text_snapshot, window, cx);
                        if matches!(error, Error::Connect(_)) {
                            this.session_lost(cx);
                        }
                    }
                    this.results.update(cx, |r, cx| r.finish(cx));
                    this.running = None;
                    if reload {
                        this.refresh_table(window, cx);
                    }
                    cx.notify();
                })
                .ok();
            }
        });
        self.running = Some(Running {
            stop,
            cancel_requested: None,
            _task: task,
        });
        cx.notify();
    }

    /// Save staged grid edits: one transaction (or a savepoint inside the
    /// open one), every UPDATE / DELETE must hit exactly one row.
    fn save_edits(
        &mut self,
        set_ix: usize,
        table: String,
        target: EditTarget,
        changes: Vec<Change>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source.clone() else {
            self.results.update(cx, |r, cx| r.save_failed(cx));
            return;
        };
        if self.running.is_some() {
            self.results.update(cx, |r, cx| r.save_failed(cx));
            window.push_notification(
                Notification::warning("A statement is running; save again when it ends."),
                cx,
            );
            return;
        }
        let production = source.environment == Environment::Production
            && settings(cx).query.confirm_production_writes;
        if production {
            let this = cx.entity().downgrade();
            let results = self.results.downgrade();
            let preview = changes
                .iter()
                .take(8)
                .map(|c| format!("• {}", one_line(&c.sql, 90)))
                .collect::<Vec<_>>()
                .join("\n");
            let more = changes.len().saturating_sub(8);
            window.open_alert_dialog(cx, move |alert, _, _| {
                let this = this.clone();
                let results = results.clone();
                let table = table.clone();
                let target = target.clone();
                let changes = changes.clone();
                alert
                    .ok_variant(ButtonVariant::Danger)
                    .title("Save changes on PRODUCTION?")
                    .description(if more > 0 {
                        format!("{preview}\n… and {more} more")
                    } else {
                        preview.clone()
                    })
                    .show_cancel(true)
                    .ok_text("Save")
                    .on_ok(move |_, window, cx| {
                        let (table, target, changes) =
                            (table.clone(), target.clone(), changes.clone());
                        this.update(cx, |c, cx| {
                            c.save_edits_now(set_ix, table, target, changes, window, cx)
                        })
                        .ok();
                        true
                    })
                    .on_cancel(move |_, _, cx| {
                        results.update(cx, |r, cx| r.save_failed(cx)).ok();
                        true
                    })
            });
            return;
        }
        self.save_edits_now(set_ix, table, target, changes, window, cx);
    }

    fn save_edits_now(
        &mut self,
        set_ix: usize,
        table: String,
        target: EditTarget,
        changes: Vec<Change>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source.clone() else {
            self.results.update(cx, |r, cx| r.save_failed(cx));
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let count = changes.len();
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = run_edits(this.clone(), source, target, changes, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                match outcome {
                    Ok(saved) => {
                        this.results.update(cx, |r, cx| {
                            r.edits_saved(set_ix, saved, cx);
                            r.info(format!("Saved {count} change(s) to {table}"), cx);
                        });
                        window.push_notification(
                            Notification::success(format!("Saved {count} change(s) to {table}")),
                            cx,
                        );
                    }
                    Err(e) => {
                        this.results.update(cx, |r, cx| r.save_failed(cx));
                        window.push_notification(
                            Notification::error(format!("Nothing was saved: {e}")),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.running = Some(Running {
            stop,
            cancel_requested: None,
            _task: task,
        });
        cx.notify();
    }

    /// Show an error in the log and move the cursor to where it happened.
    /// The session died (network, tunnel, server timeout): forget it so the
    /// next run reconnects, and say what happened to an open transaction.
    fn session_lost(&mut self, cx: &mut Context<Self>) {
        let had_transaction = self.in_transaction;
        self.session = None;
        self.cancel = None;
        self.in_transaction = false;
        self.end_transaction(false, cx);
        self.results.update(cx, |r, cx| {
            r.info(
                if had_transaction {
                    "The connection was lost; the open transaction was rolled back by the \
                     server. The next run reconnects."
                } else {
                    "The connection was lost; the next run reconnects."
                },
                cx,
            )
        });
        cx.notify();
    }

    fn report_error(
        &mut self,
        error: &Error,
        position: Option<usize>,
        text_snapshot: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let unchanged = self.text(cx) == text_snapshot;
        let location = position.filter(|_| unchanged).map(|offset| {
            let (line, col) = tabula_sql::line_col(text_snapshot, offset);
            self.editor.update(cx, |e, cx| {
                e.set_selected_range(offset..offset, cx);
                e.focus(window, cx);
            });
            format!("line {line}, column {col}")
        });
        self.results.update(cx, |r, cx| r.fail(error, location, cx));
    }

    /// A colored strip naming the environment, on every console of a
    /// Staging or Production connection, so it is right where Run is.
    fn render_environment(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let source = self.source.as_ref()?;
        if !matches!(
            source.environment,
            Environment::Production | Environment::Staging
        ) {
            return None;
        }
        let color = crate::connections::environment_color(source.environment, cx)?;
        let database = self
            .database
            .clone()
            .or_else(|| self.databases.read(cx).default_name().map(str::to_owned));
        let mut text = format!(
            "{} · {}",
            source.environment.to_string().to_uppercase(),
            source.display_name()
        );
        if let Some(db) = database {
            text.push_str(&format!(" / {db}"));
        }
        if source.read_only {
            text.push_str(" · read-only");
        } else {
            text.push_str(match self.tx_mode {
                TxMode::Manual => " · writes wait for Commit",
                TxMode::Auto => " · auto-commit: writes are final at once",
            });
        }
        Some(
            div()
                .w_full()
                .px_2()
                .py_0p5()
                .bg(color)
                .text_color(cx.theme().background)
                .text_xs()
                .font_semibold()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(text)
                .into_any_element(),
        )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.source.is_some();
        let running = self.running.is_some();
        let manual = self.tx_mode == TxMode::Manual;
        let switchable = connected && self.databases.read(cx).switchable();
        let locked = self.in_transaction || running;

        let view = self.table_view.as_ref();
        let show_sql = view.is_some_and(|v| v.show_sql);
        h_flex()
            .gap_1()
            // Wrap instead of pushing Commit / Rollback off a narrow window.
            .flex_wrap()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .when_some(view, |this, v| {
                // Data view: the table keeps its database; filter and sort.
                let database = self
                    .database
                    .clone()
                    .or_else(|| self.databases.read(cx).default_name().map(str::to_owned));
                this.when_some(database.filter(|_| switchable), |this, db| {
                    this.child(
                        div()
                            .mr_1()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{db} ·")),
                    )
                })
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .mr_1()
                        .child(format!("{}.{}", v.schema, v.table)),
                )
                .child(
                    Button::new("refresh-table")
                        .small()
                        .primary()
                        .icon(IconName::RefreshCw)
                        .label("Refresh")
                        .tooltip("Reload with the condition and order (Enter in either box)")
                        .disabled(!connected || running)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.refresh_table(window, cx)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(160.))
                        .child(Input::new(&v.condition).small().cleanable(true)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(120.))
                        .max_w(px(220.))
                        .child(Input::new(&v.order).small().cleanable(true)),
                )
            })
            .when(view.is_none() && switchable, |this| {
                this.child(
                    div().w(px(180.)).mr_1().child(
                        Select::new(&self.db_select)
                            .small()
                            .icon(IconName::Database)
                            .placeholder("Database")
                            .disabled(locked),
                    ),
                )
            })
            .when(view.is_none(), |this| {
                this.child(
                    Button::new("run")
                        .small()
                        .primary()
                        .icon(IconName::Play)
                        .label("Run")
                        .tooltip(concat!(
                            "Run statement at cursor or selection (",
                            crate::primary_label!("Enter"),
                            ")"
                        ))
                        .disabled(!connected || running)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.run_statement(window, cx)),
                        ),
                )
                .child(
                    Button::new("run-script")
                        .small()
                        .icon(IconName::ListVideo)
                        .label("Run script")
                        .tooltip(concat!(
                            "Run every statement (",
                            crate::primary_label!("Shift+Enter"),
                            ")"
                        ))
                        .disabled(!connected || running)
                        .on_click(cx.listener(|this, _, window, cx| this.run_script(window, cx))),
                )
            })
            .map(|this| {
                let cancelling = self.running.as_ref().and_then(|r| r.cancel_requested);
                match cancelling {
                    Some(at) if at.elapsed() >= FORCE_STOP_AFTER => this.child(
                        Button::new("force-stop")
                            .small()
                            .danger()
                            .icon(IconName::Square)
                            .label("Force stop")
                            .tooltip(
                                "The cancel did not get through: close this session and end \
                                 it on the server (an open transaction is rolled back)",
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.force_stop(window, cx)),
                            ),
                    ),
                    Some(_) => this.child(
                        Button::new("cancel")
                            .small()
                            .icon(IconName::Square)
                            .label("Cancelling…")
                            .disabled(true),
                    ),
                    None => this.child(
                        Button::new("cancel")
                            .small()
                            .icon(IconName::Square)
                            .label("Cancel")
                            .tooltip(concat!("Cancel (", crate::primary_label!("."), ")"))
                            .disabled(!running)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    ),
                }
            })
            .child(div().w_px().h_4().mx_2().bg(cx.theme().border))
            .child(
                Button::new("tx-mode")
                    .small()
                    .ghost()
                    .label(if manual { "Tx: Manual" } else { "Tx: Auto" })
                    .tooltip(if self.in_transaction {
                        "Commit or roll back before switching"
                    } else {
                        "Switch between auto-commit and manual transactions"
                    })
                    .disabled(self.in_transaction)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mode = if manual { TxMode::Auto } else { TxMode::Manual };
                        this.set_tx_mode(mode, cx);
                    })),
            )
            // A data view in auto-commit has nothing to commit: keep room for
            // the condition boxes.
            .when(view.is_none() || manual || self.in_transaction, |this| {
                this.child(
                    Button::new("commit")
                        .small()
                        .ghost()
                        .icon(IconName::Check)
                        .label("Commit")
                        .disabled(!self.in_transaction || running)
                        .on_click(cx.listener(|this, _, window, cx| this.commit(window, cx))),
                )
                .child(
                    Button::new("rollback")
                        .small()
                        .ghost()
                        .icon(IconName::Undo2)
                        .label("Rollback")
                        .disabled(!self.in_transaction || running)
                        .on_click(cx.listener(|this, _, window, cx| this.rollback(window, cx))),
                )
            })
            .when(view.is_some(), |this| {
                this.child(div().w_px().h_4().mx_2().bg(cx.theme().border))
                    .child(
                        Button::new("show-sql")
                            .small()
                            .ghost()
                            .icon(IconName::Code)
                            .label("SQL")
                            .selected(show_sql)
                            .tooltip("Show the query behind this view")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(v) = this.table_view.as_mut() {
                                    v.show_sql = !v.show_sql;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("open-in-console")
                            .small()
                            .ghost()
                            .icon(IconName::SquareTerminal)
                            .label("To console")
                            .tooltip("Write your own query from this view in a new console")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(sql) = this.table_sql(cx) {
                                    cx.emit(ConsoleEvent::OpenInConsole {
                                        sql,
                                        database: this.database.clone(),
                                    });
                                }
                            })),
                    )
            })
            .when(self.in_transaction, |this| {
                let age = self.tx_since.map(|t| t.elapsed()).unwrap_or_default();
                let minutes = settings(cx).query.transaction_warn_minutes;
                let long = minutes > 0 && age >= Duration::from_secs(u64::from(minutes) * 60);
                let color = if long {
                    cx.theme().danger
                } else {
                    cx.theme().warning
                };
                this.child(
                    div()
                        .id("tx-open")
                        .ml_2()
                        .px_1p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(color)
                        .text_xs()
                        .font_semibold()
                        .text_color(color)
                        .min_w_0()
                        .truncate()
                        .child(format!("TRANSACTION OPEN · {}", format_age(age)))
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(
                                "Uncommitted changes are invisible to others, and the rows \
                                 they touched stay locked until you Commit or Rollback.",
                            )
                            .build(window, cx)
                        }),
                )
            })
    }
}

impl Render for ConsoleTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.track_transaction(window, cx);
        if let Some(view) = &self.table_view {
            // Data view: the grid takes the whole tab; the SQL is optional.
            let show_sql = view.show_sql;
            return v_flex()
                .size_full()
                .children(self.render_environment(cx))
                .child(self.render_header(cx))
                .when(show_sql, |this| {
                    this.child(
                        div()
                            .h(px(96.))
                            .flex_shrink_0()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(Editor::new(&self.editor).bordered(false).h_full()),
                    )
                })
                .child(div().flex_1().min_h_0().child(self.results.clone()))
                .into_any_element();
        }
        v_flex()
            .size_full()
            .children(self.render_environment(cx))
            .child(self.render_header(cx))
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable(("console", cx.entity_id()))
                        .child(
                            resizable_panel()
                                .size(px(300.))
                                .child(Editor::new(&self.editor).bordered(false).h_full()),
                        )
                        .child(resizable_panel().size(px(300.)).child(self.results.clone())),
                ),
            )
            .into_any_element()
    }
}

/// Execute `plan` statement by statement. On failure, returns the error and
/// where in the editor text it happened (if known).
/// How long a pre-write row count may take before the dialog opens without it.
const COUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run each `SELECT count(*)` and describe the result, one line per write.
async fn count_rows(session: Arc<dyn Connection>, counts: Vec<(String, String)>) -> Vec<String> {
    let mut lines = Vec::with_capacity(counts.len());
    for (sql, label) in counts {
        let conn = session.clone();
        let read = runtime::run(async move {
            match tokio::time::timeout(COUNT_TIMEOUT, crate::edit::collect_columns(&*conn, &sql))
                .await
            {
                Ok(r) => r.map(Some),
                Err(_) => {
                    // Stop the count on the server so the session is free.
                    conn.cancel_handle().cancel().await.ok();
                    Ok(None)
                }
            }
        })
        .await;
        let n = match read {
            Ok(Some((_, rows))) => rows
                .first()
                .and_then(|r| r.first())
                .map(|v| v.display().into_owned()),
            Ok(None) => {
                lines.push(format!(
                    "• Rows to change: unknown (counting took over {}s):  {label}",
                    COUNT_TIMEOUT.as_secs()
                ));
                continue;
            }
            Err(e) => {
                tracing::warn!("counting rows before a write: {e}");
                None
            }
        };
        lines.push(match n {
            Some(n) => format!("• Will change {n} row(s):  {label}"),
            None => format!("• Rows to change: unknown (the count failed):  {label}"),
        });
    }
    lines
}

async fn run_plan(
    this: WeakEntity<ConsoleTab>,
    source: Arc<Source>,
    plan: Vec<Planned>,
    stop: Arc<AtomicBool>,
    cx: &mut AsyncWindowContext,
) -> Result<(), (Error, Option<usize>)> {
    let fail_at = |offset: Option<usize>| move |e: Error| (e, offset);

    // Open the session on first use.
    let session = ensure_session(&this, &source, cx)
        .await
        .map_err(fail_at(None))?;

    let (plan, cleanup): (Vec<_>, Vec<_>) = plan.into_iter().partition(|p| !p.cleanup);
    let result: Result<(), (Error, Option<usize>)> = async {
        for planned in plan {
            if stop.load(Ordering::SeqCst) {
                return Err((Error::Cancelled, None));
            }
            let (manual, in_tx) = this
                .update(cx, |t, _| (t.tx_mode == TxMode::Manual, t.in_transaction))
                .map_err(|_| (Error::Cancelled, None))?;

            // Manual mode: open a transaction before the first real statement.
            if manual && !in_tx && !matches!(planned.kind, StatementKind::Transaction(_)) {
                let begin = session.begin_statement();
                execute_one(&this, &session, begin, cx)
                    .await
                    .map_err(fail_at(None))?;
                this.update(cx, |t, cx| {
                    t.in_transaction = true;
                    cx.notify();
                })
                .ok();
            }

            let started = Instant::now();
            let capture = if planned.kind == StatementKind::Dml {
                Some(capture_before(&this, &session, &planned, cx).await)
            } else {
                None
            };
            let outcome = execute_bound(&this, &session, &planned.sql, &planned.bind, cx).await;
            if let (Some(capture), Ok(done)) = (capture, &outcome) {
                let rows = done.as_ref().and_then(|(rows, _)| *rows);
                let entry =
                    capture_after(&this, &session, &source, &planned.sql, capture, rows, cx).await;
                this.update(cx, |t, cx| {
                    let committed = !t.in_transaction;
                    t.log_changes(vec![entry], committed, cx);
                })
                .ok();
            }
            // MySQL commits the open transaction before DDL (and LOCK
            // TABLES, OPTIMIZE...): the badge and Commit/Rollback must not
            // suggest it can still be rolled back.
            if tabula_sql::analyze(&planned.sql, Dialect::MySql).implicit_commit
                && committed_implicitly(&outcome)
            {
                this.update(cx, |t, cx| {
                    if t.in_transaction && t.dialect() == Dialect::MySql {
                        t.in_transaction = false;
                        t.end_transaction(true, cx);
                        t.results.update(cx, |r, cx| {
                            r.info(
                                "MySQL committed the open transaction before this statement: \
                                 its changes are final.",
                                cx,
                            )
                        });
                        cx.notify();
                    }
                })
                .ok();
            }
            let entry = HistoryEntry {
                at: HistoryEntry::now_ms(),
                connection_id: source.id.clone(),
                source: match this.update(cx, |t, _| t.database.clone()).ok().flatten() {
                    Some(db) => format!("{} / {db}", source.display_name()),
                    None => source.display_name(),
                },
                sql: planned.sql.clone(),
                elapsed_ms: match &outcome {
                    Ok(Some((_, elapsed))) => elapsed.as_millis() as u64,
                    _ => started.elapsed().as_millis() as u64,
                },
                rows: match &outcome {
                    Ok(Some((rows, _))) => *rows,
                    _ => None,
                },
                error: outcome.as_ref().err().map(|e| e.to_string()),
                change: None,
            };
            this.update(cx, |t, cx| {
                if settings(cx).history.enabled {
                    t.history.update(cx, |h, cx| h.record(entry, cx));
                }
            })
            .ok();
            outcome.map_err(|e| {
                let position = match &e {
                    Error::Query(q) => q
                        .position
                        .map(|p| tabula_sql::char_pos_to_byte(&planned.sql, p as usize)),
                    _ => None,
                };
                (e, planned.offset.map(|o| o + position.unwrap_or(0)))
            })?;

            if planned.kind == StatementKind::Ddl {
                // New or dropped objects must reach completion and inspections.
                this.update(cx, |t, cx| {
                    let metadata = t.completion.borrow().metadata.clone();
                    metadata.update(cx, |m, cx| m.refresh(cx));
                })
                .ok();
            }

            if let StatementKind::Transaction(tx) = planned.kind {
                this.update(cx, |t, cx| {
                    match tx {
                        TxControl::Begin => t.in_transaction = true,
                        TxControl::Commit | TxControl::Rollback => {
                            t.in_transaction = false;
                            t.end_transaction(tx == TxControl::Commit, cx);
                        }
                        TxControl::Savepoint => {}
                    }
                    cx.notify();
                })
                .ok();
            }
        }
        Ok(())
    }
    .await;

    // Cleanup statements always run; their errors matter only if the
    // statements before them succeeded.
    for planned in cleanup {
        let outcome = execute_one(&this, &session, &planned.sql, cx).await;
        if let (Ok(_), StatementKind::Transaction(tx)) = (&outcome, planned.kind) {
            this.update(cx, |t, cx| {
                match tx {
                    TxControl::Begin => t.in_transaction = true,
                    TxControl::Commit | TxControl::Rollback => {
                        t.in_transaction = false;
                        t.end_transaction(tx == TxControl::Commit, cx);
                    }
                    TxControl::Savepoint => {}
                }
                cx.notify();
            })
            .ok();
        }
        if result.is_ok() {
            outcome.map_err(fail_at(None))?;
        }
    }
    result
}

/// Run one statement, streaming its events into the results panel. Returns
/// the row count and server time from its `Done` event.
async fn execute_one(
    this: &WeakEntity<ConsoleTab>,
    session: &Arc<dyn Connection>,
    sql: &str,
    cx: &mut AsyncWindowContext,
) -> Result<Option<(Option<u64>, Duration)>, Error> {
    execute_bound(this, session, sql, &[], cx).await
}

/// [`execute_one`] with bind parameters (sent as real parameters, never
/// spliced into the text).
async fn execute_bound(
    this: &WeakEntity<ConsoleTab>,
    session: &Arc<dyn Connection>,
    sql: &str,
    bind: &[Value],
    cx: &mut AsyncWindowContext,
) -> Result<Option<(Option<u64>, Duration)>, Error> {
    this.update(cx, |t, cx| t.results.update(cx, |r, cx| r.begin(sql, cx)))
        .map_err(|_| Error::Cancelled)?;
    let conn = session.clone();
    let owned = sql.to_owned();
    let bind = bind.to_vec();
    let mut stream = runtime::run(async move {
        if bind.is_empty() {
            conn.execute(&owned, BATCH_SIZE).await
        } else {
            conn.execute_with_params(&owned, &bind, BATCH_SIZE).await
        }
    })
    .await?;
    let started = Instant::now();
    let limit = this
        .update(cx, |_, cx| settings(cx).query.max_result_rows as usize)
        .map_err(|_| Error::Cancelled)?;
    let mut kept = 0usize;
    // Past the row limit: rows are read and dropped, never stored.
    let mut over_limit = false;
    let mut skipped = 0u64;
    let mut done = None;
    while let Some(event) = stream.next().await {
        let event = match event {
            // The cancel we sent at the limit ended the statement.
            Err(Error::Cancelled) if over_limit => break,
            other => other?,
        };
        let event = match event {
            QueryEvent::Rows(_) if over_limit => {
                if let QueryEvent::Rows(rows) = &event {
                    skipped += rows.len() as u64;
                }
                continue;
            }
            QueryEvent::Rows(mut rows) if limit > 0 && kept + rows.len() > limit => {
                skipped += (kept + rows.len() - limit) as u64;
                rows.truncate(limit - kept);
                over_limit = true;
                stop_at_limit(this, limit, cx).await;
                QueryEvent::Rows(rows)
            }
            other => other,
        };
        if let QueryEvent::Rows(rows) = &event {
            kept += rows.len();
        }
        if let QueryEvent::Done {
            rows_affected,
            elapsed,
        } = &event
        {
            done = Some((*rows_affected, *elapsed));
        }
        this.update_in(cx, |t, window, cx| {
            t.results.update(cx, |r, cx| r.apply(event, window, cx))
        })
        .map_err(|_| Error::Cancelled)?;
    }
    if over_limit {
        let done_at = done.map(|(_, e)| e).unwrap_or_else(|| started.elapsed());
        if done.is_none() {
            // Cancelled at the limit: close the result like a normal end.
            this.update_in(cx, |t, window, cx| {
                t.results.update(cx, |r, cx| {
                    r.apply(
                        QueryEvent::Done {
                            rows_affected: Some(kept as u64),
                            elapsed: done_at,
                        },
                        window,
                        cx,
                    )
                })
            })
            .map_err(|_| Error::Cancelled)?;
            done = Some((Some(kept as u64), done_at));
        }
        let more = if skipped > 0 && done.is_some_and(|(r, _)| r != Some(kept as u64)) {
            format!("{skipped}+ more were skipped")
        } else {
            "the rest were not fetched".to_owned()
        };
        this.update(cx, |t, cx| {
            t.results.update(cx, |r, cx| {
                r.info(
                    format!(
                        "Showing the first {limit} rows; {more} to protect memory. Add a \
                         LIMIT or a WHERE, page on the server, or use Export to get every \
                         row (Settings › Max rows in a result)."
                    ),
                    cx,
                )
            })
        })
        .ok();
    }
    Ok(done)
}

/// A result reached the row limit. Outside a transaction, cancel the
/// statement so the server stops sending rows. Inside a PostgreSQL
/// transaction a cancel would abort the whole transaction, so the remaining
/// rows are read and dropped instead (memory stays flat; Cancel still works).
async fn stop_at_limit(this: &WeakEntity<ConsoleTab>, limit: usize, cx: &mut AsyncWindowContext) {
    let cancel = this
        .update(cx, |t, _| {
            let poisons_tx = t.in_transaction && t.dialect() == Dialect::Postgres;
            (!poisons_tx).then(|| t.cancel.clone()).flatten()
        })
        .ok()
        .flatten();
    tracing::info!("result reached the {limit}-row limit");
    // Awaited, so the cancel reaches the server before the next statement of
    // a script can start (a late cancel would hit that one instead).
    if let Some(cancel) = cancel
        && let Err(e) = runtime::run(async move { cancel.cancel().await }).await
    {
        tracing::warn!("cancel at the row limit: {e}");
    }
}

/// Distinct parameter names of the statements still to bind, in order.
fn param_names(plan: &[Planned], dialect: Dialect) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for p in plan.iter().filter(|p| p.bind.is_empty() && !p.cleanup) {
        for param in tabula_sql::extract_params(&p.sql, dialect) {
            if !names.contains(&param.name) {
                names.push(param.name);
            }
        }
    }
    names
}

/// Rewrite each statement to the driver's placeholders and attach values.
fn bind_plan(
    plan: Vec<Planned>,
    values: &HashMap<String, String>,
    dialect: Dialect,
) -> Vec<Planned> {
    plan.into_iter()
        .map(|mut p| {
            if p.bind.is_empty() && !tabula_sql::extract_params(&p.sql, dialect).is_empty() {
                let (sql, names) = tabula_sql::rewrite_params_for_dialect(&p.sql, dialect);
                p.bind = names
                    .iter()
                    .map(|n| param_value(values.get(n).map(String::as_str).unwrap_or("")))
                    .collect();
                p.sql = sql;
            }
            p
        })
        .collect()
}

/// A typed parameter value: `NULL`, canonical integers and decimals as
/// numbers, anything else as text (the server converts it).
fn param_value(text: &str) -> Value {
    let t = text.trim();
    if t.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    if let Ok(i) = t.parse::<i64>()
        && i.to_string() == t
    {
        return Value::Int(i);
    }
    Value::Text(text.to_owned())
}

/// `45s`, `3m 12s`, `1h 05m`.
fn format_age(age: Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs / 60 % 60),
    }
}

fn one_line(sql: &str, max: usize) -> String {
    let s = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s
    }
}

/// The console's session, opened on first use.
async fn ensure_session(
    this: &WeakEntity<ConsoleTab>,
    source: &Arc<Source>,
    cx: &mut AsyncWindowContext,
) -> Result<Arc<dyn Connection>, Error> {
    let existing = this
        .update(cx, |t, _| t.session.clone())
        .map_err(|_| Error::Cancelled)?;
    if let Some(session) = existing {
        return Ok(session);
    }
    let database = this.update(cx, |t, _| t.database.clone()).ok().flatten();
    let target = target_in(source, database.as_deref());
    this.update(cx, |t, cx| {
        t.results
            .update(cx, |r, cx| r.info(format!("Connecting to {target}…"), cx))
    })
    .ok();
    let (conn, version) = source.open_database(database).await?;
    this.update(cx, |t, cx| {
        t.cancel = Some(conn.cancel_handle());
        t.session = Some(conn.clone());
        t.results
            .update(cx, |r, cx| r.info(format!("New session: {version}"), cx));
    })
    .ok();
    Ok(conn)
}

fn source_label(source: &Source, database: Option<&str>) -> String {
    match database {
        Some(db) => format!("{} / {db}", source.display_name()),
        None => source.display_name(),
    }
}

/// Rows the change log keeps per statement; a statement changing more is
/// logged without its old values.
const CAPTURE_LIMIT: usize = 1000;

/// What was read before a console INSERT / UPDATE / DELETE ran.
struct Capture {
    write: Option<tabula_sql::WriteTarget>,
    target: Option<EditTarget>,
    before: Vec<Row>,
    columns: Vec<String>,
    note: Option<String>,
}

/// Read the rows an UPDATE or DELETE is about to change, and find the
/// table's primary key, so the change log can show the old values and undo
/// them.
async fn capture_before(
    this: &WeakEntity<ConsoleTab>,
    session: &Arc<dyn Connection>,
    planned: &Planned,
    cx: &mut AsyncWindowContext,
) -> Capture {
    let mut capture = Capture {
        write: None,
        target: None,
        before: Vec::new(),
        columns: Vec::new(),
        note: None,
    };
    let Ok((dialect, (catalog, schema))) = this.update(cx, |t, cx| {
        (t.dialect(), t.results.read(cx).catalog_info(cx))
    }) else {
        return capture;
    };
    let Some(write) = tabula_sql::write_target(&planned.sql, dialect) else {
        capture.note = Some(
            "Rows not captured: only single-table INSERT, UPDATE and DELETE statements \
             without joins or aliases are."
                .into(),
        );
        return capture;
    };
    let select = write.select_sql();
    capture.write = Some(write);
    let Some(select) = select else {
        capture.note = Some("Inserted rows are not captured; undo by deleting them.".into());
        return capture;
    };
    if !planned.bind.is_empty() {
        capture.note = Some("Rows not captured: the statement uses parameters.".into());
        return capture;
    }
    let limited = format!("{select} LIMIT {}", CAPTURE_LIMIT + 1);
    let read = {
        let conn = session.clone();
        runtime::run(async move { crate::edit::collect_columns(&*conn, &limited).await }).await
    };
    let (columns, rows) = match read {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("change log: reading rows before a write: {e}");
            capture.note = Some("Old values not captured: reading the rows first failed.".into());
            return capture;
        }
    };
    if rows.len() > CAPTURE_LIMIT {
        capture.note = Some(format!(
            "More than {CAPTURE_LIMIT} rows changed; their old values were not kept."
        ));
        return capture;
    }
    match crate::edit::resolve_target(&select, dialect, &columns, &catalog, schema.as_deref()) {
        Ok(target) => capture.target = Some(target),
        Err(crate::edit::Resolve::ReadOnly(reason)) => {
            capture.note = Some(format!("No undo SQL: {reason}."));
        }
        Err(_) => {
            capture.note = Some("No undo SQL: the table's metadata was not loaded yet.".into());
        }
    }
    capture.before = rows;
    capture.columns = columns;
    capture
}

/// After a console write succeeded: read the rows as they are now and build
/// the change-log entry.
async fn capture_after(
    this: &WeakEntity<ConsoleTab>,
    session: &Arc<dyn Connection>,
    source: &Source,
    sql: &str,
    capture: Capture,
    affected: Option<u64>,
    cx: &mut AsyncWindowContext,
) -> HistoryEntry {
    let database = this.update(cx, |t, _| t.database.clone()).ok().flatten();
    let kind = capture.write.as_ref().map(|w| w.kind);
    let mut note = capture.note;
    let mut record = match &capture.target {
        Some(target) => {
            let mut pairs: Vec<(Option<Row>, Option<Row>)> = capture
                .before
                .iter()
                .map(|b| (Some(b.clone()), None))
                .collect();
            if kind == Some(tabula_sql::WriteKind::Update) && !pairs.is_empty() {
                let filter = capture
                    .before
                    .iter()
                    .map(|b| format!("({})", target.key_filter(b)))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let table = &capture.write.as_ref().expect("update").table;
                let select = format!("SELECT * FROM {table} WHERE {filter}");
                let read = {
                    let conn = session.clone();
                    runtime::run(async move { crate::edit::collect_columns(&*conn, &select).await })
                        .await
                };
                match read {
                    Ok((_, after)) => {
                        let key =
                            |r: &Row| target.key.iter().map(|&k| r[k].clone()).collect::<Vec<_>>();
                        for pair in &mut pairs {
                            let k = key(pair.0.as_ref().expect("before"));
                            pair.1 = after.iter().find(|a| key(a) == k).cloned();
                        }
                        if pairs.iter().any(|p| p.1.is_none()) {
                            note = Some(
                                "No undo SQL: some rows were not found by their key after \
                                 the update (was the primary key changed?)."
                                    .into(),
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("change log: reading rows after an update: {e}");
                        note =
                            Some("No undo SQL: reading the rows after the update failed.".into());
                    }
                }
            }
            let mut record = target.change_record(database.clone(), &pairs);
            if note.is_some() {
                record.undo = None;
            }
            record
        }
        None => tabula_config::ChangeRecord {
            database: database.clone(),
            table: capture
                .write
                .as_ref()
                .map(|w| w.table.clone())
                .unwrap_or_else(|| "(unknown table)".into()),
            columns: capture.columns.clone(),
            rows: capture
                .before
                .iter()
                .map(|r| tabula_config::RowChange {
                    before: Some(
                        r.iter()
                            .map(|v| (!matches!(v, Value::Null)).then(|| crate::edit::edit_text(v)))
                            .collect(),
                    ),
                    after: None,
                })
                .collect(),
            undo: None,
            note: None,
        },
    };
    if record.note.is_none() {
        record.note = note;
    }
    HistoryEntry {
        at: HistoryEntry::now_ms(),
        connection_id: source.id.clone(),
        source: source_label(source, database.as_deref()),
        sql: sql.to_owned(),
        elapsed_ms: 0,
        rows: affected,
        error: None,
        change: Some(record),
    }
}

/// Run a statement on the Tokio runtime and collect its rows.
async fn collect(
    session: &Arc<dyn Connection>,
    sql: &str,
) -> Result<(Vec<Row>, Option<u64>), Error> {
    let conn = session.clone();
    let owned = sql.to_owned();
    runtime::run(async move { crate::edit::collect(&*conn, &owned).await }).await
}

/// Execute saved-edit statements atomically and return the stored rows.
async fn run_edits(
    this: WeakEntity<ConsoleTab>,
    source: Arc<Source>,
    target: EditTarget,
    changes: Vec<Change>,
    cx: &mut AsyncWindowContext,
) -> Result<Vec<(ChangeKind, Option<Row>)>, Error> {
    let save_started = Instant::now();
    let session = ensure_session(&this, &source, cx).await?;
    let (manual, in_tx) = this
        .update(cx, |t, _| (t.tx_mode == TxMode::Manual, t.in_transaction))
        .map_err(|_| Error::Cancelled)?;
    // Our own transaction in auto-commit mode; otherwise a savepoint inside
    // the user's transaction, so a failure undoes only this save.
    let own_tx = !in_tx && !manual;
    if !in_tx {
        collect(&session, session.begin_statement()).await?;
        if manual {
            this.update(cx, |t, cx| {
                t.in_transaction = true;
                cx.notify();
            })
            .ok();
        }
    }
    if !own_tx {
        collect(&session, "SAVEPOINT tabula_edit").await?;
    }

    let mut saved = Vec::with_capacity(changes.len());
    let mut failure = None;
    for change in &changes {
        let started = Instant::now();
        let result = {
            let (conn, change) = (session.clone(), change.clone());
            runtime::run(async move { crate::edit::apply_change(&*conn, &change).await }).await
        };
        let entry = HistoryEntry {
            at: HistoryEntry::now_ms(),
            connection_id: source.id.clone(),
            source: match this.update(cx, |t, _| t.database.clone()).ok().flatten() {
                Some(db) => format!("{} / {db}", source.display_name()),
                None => source.display_name(),
            },
            sql: change.sql.clone(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            rows: result.as_ref().ok().map(|_| 1),
            error: result.as_ref().err().map(|e| e.to_string()),
            change: None,
        };
        this.update(cx, |t, cx| {
            if settings(cx).history.enabled {
                t.history.update(cx, |h, cx| h.record(entry, cx));
            }
        })
        .ok();
        match result {
            Ok(row) => saved.push((change.kind, row)),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }

    match failure {
        None => {
            if own_tx {
                collect(&session, "COMMIT").await?;
            } else {
                collect(&session, "RELEASE SAVEPOINT tabula_edit").await?;
            }
            let pairs: Vec<(Option<Row>, Option<Row>)> = changes
                .iter()
                .zip(&saved)
                .map(|(c, (_, after))| (c.before.clone(), after.clone()))
                .collect();
            this.update(cx, |t, cx| {
                let record = target.change_record(t.database.clone(), &pairs);
                let entry = HistoryEntry {
                    at: HistoryEntry::now_ms(),
                    connection_id: source.id.clone(),
                    source: source_label(&source, t.database.as_deref()),
                    sql: changes
                        .iter()
                        .map(|c| format!("{};", c.sql))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    elapsed_ms: save_started.elapsed().as_millis() as u64,
                    rows: Some(saved.len() as u64),
                    error: None,
                    change: Some(record),
                };
                t.log_changes(vec![entry], own_tx, cx);
            })
            .ok();
            Ok(saved)
        }
        Some(e) => {
            let undo = if own_tx {
                collect(&session, "ROLLBACK").await
            } else {
                match collect(&session, "ROLLBACK TO SAVEPOINT tabula_edit").await {
                    Ok(_) => collect(&session, "RELEASE SAVEPOINT tabula_edit").await,
                    Err(e) => Err(e),
                }
            };
            if let Err(undo) = undo {
                tracing::warn!("undoing a failed save: {undo}");
            }
            Err(e)
        }
    }
}

/// `user@host:port/db` of `config`, in `database` when the console switched.
pub fn target_in(config: &tabula_core::ConnectionConfig, database: Option<&str>) -> String {
    match database {
        Some(db) if config.kind != tabula_core::DriverKind::Sqlite => {
            let mut config = config.clone();
            config.database = Some(db.to_owned());
            config.display_target()
        }
        _ => config.display_target(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Planned, Value, bind_plan, param_names, param_value};
    use std::collections::HashMap;
    use tabula_sql::{Dialect, StatementKind};

    fn planned(sql: &str) -> Planned {
        Planned {
            sql: sql.into(),
            offset: None,
            kind: StatementKind::Query,
            cleanup: false,
            bind: Vec::new(),
        }
    }

    #[test]
    fn binds_named_parameters_per_dialect() {
        let plan = vec![planned(
            "SELECT * FROM t WHERE a = :id AND b = :name OR c = :id",
        )];
        assert_eq!(param_names(&plan, Dialect::Postgres), ["id", "name"]);
        let values: HashMap<String, String> =
            [("id".into(), "7".into()), ("name".into(), "O'Neil".into())].into();
        let pg = bind_plan(plan.clone(), &values, Dialect::Postgres);
        assert_eq!(
            pg[0].sql,
            "SELECT * FROM t WHERE a = $1 AND b = $2 OR c = $3"
        );
        assert_eq!(
            pg[0].bind,
            [Value::Int(7), Value::Text("O'Neil".into()), Value::Int(7)]
        );
        let my = bind_plan(plan, &values, Dialect::MySql);
        assert_eq!(my[0].sql, "SELECT * FROM t WHERE a = ? AND b = ? OR c = ?");
        // Bound statements are not asked again.
        assert!(param_names(&my, Dialect::MySql).is_empty());
    }

    #[test]
    fn typed_values() {
        assert_eq!(param_value("NULL"), Value::Null);
        assert_eq!(param_value("-12"), Value::Int(-12));
        assert_eq!(param_value("007"), Value::Text("007".into()));
        assert_eq!(param_value("1.5"), Value::Text("1.5".into()));
        assert_eq!(param_value(""), Value::Text(String::new()));
    }

    #[test]
    fn casts_and_strings_are_not_parameters() {
        let plan = vec![planned("SELECT a::text, ':x' FROM t")];
        assert!(param_names(&plan, Dialect::Postgres).is_empty());
    }
}

/// Whether MySQL already committed the open transaction for a statement
/// that commits implicitly. The commit happens after parsing, so only a
/// syntax error (1064) leaves the transaction open; a failure while running
/// (unknown column, duplicate name, missing table...) comes after it.
fn committed_implicitly<T>(outcome: &Result<T, Error>) -> bool {
    match outcome {
        Ok(_) => true,
        Err(Error::Query(q)) => q.code.as_deref() != Some("1064"),
        // Cancelled or connection lost: unknown, the session handling
        // decides what is still open.
        Err(_) => false,
    }
}

#[cfg(test)]
mod implicit_commit_tests {
    use super::committed_implicitly;
    use tabula_core::{Error, QueryError};

    fn query_err(code: &str) -> Result<(), Error> {
        let mut q = QueryError::new("x");
        q.code = Some(code.into());
        Err(Error::Query(q))
    }

    #[test]
    fn only_syntax_errors_keep_the_transaction() {
        assert!(committed_implicitly(&Ok::<(), Error>(())));
        assert!(committed_implicitly(&query_err("1060"))); // duplicate column
        assert!(committed_implicitly(&query_err("1146"))); // no such table
        assert!(!committed_implicitly(&query_err("1064"))); // syntax
        assert!(!committed_implicitly(&Err::<(), _>(Error::Cancelled)));
    }
}
