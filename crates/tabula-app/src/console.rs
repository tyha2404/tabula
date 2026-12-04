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
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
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
use crate::edit::{Change, ChangeKind};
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
    /// Run `sql` in a new console named `title`, on `database`.
    OpenQuery {
        title: String,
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
    _task: Task<()>,
}

pub struct ConsoleTab {
    pub title: SharedString,
    /// `schema.table` this console was opened for from the explorer.
    pub table: Option<String>,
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
    running: Option<Running>,
    /// Debounced re-inspection after an edit.
    inspect_task: Option<Task<()>>,
    /// Last values given for query parameters, by name.
    param_values: HashMap<String, String>,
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
                        changes,
                    } => {
                        this.save_edits(*set_ix, table.clone(), changes.clone(), window, cx);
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
            editor,
            results,
            source: None,
            history,
            databases,
            database,
            db_select,
            completion,
            session: None,
            cancel: None,
            tx_mode: if prefs.query.manual_transactions {
                TxMode::Manual
            } else {
                TxMode::Auto
            },
            in_transaction: false,
            running: None,
            inspect_task: None,
            param_values: HashMap::new(),
            _subscriptions: subscriptions,
        };
        this.schedule_inspect(cx);
        // Consoles opened after the database list loaded get no change
        // notification: fill the picker now.
        this.sync_database_picker(window, cx);
        this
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
    fn effective_database(&self, cx: &App) -> Option<String> {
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
        self.run_statements(statements, window, cx);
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
                .child(gpui_kit::component::input::Input::new(&field))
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
        self.run_statements(statements, window, cx);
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

    pub fn set_tx_mode(&mut self, mode: TxMode, cx: &mut Context<Self>) {
        if !self.in_transaction {
            self.tx_mode = mode;
            cx.notify();
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(running) = &self.running else { return };
        running.stop.store(true, Ordering::SeqCst);
        if let Some(cancel) = self.cancel.clone() {
            cx.background_spawn(async move {
                if let Err(e) = runtime::run(async move { cancel.cancel().await }).await {
                    tracing::warn!("cancel failed: {e}");
                }
            })
            .detach();
        }
    }

    /// Analyze statements, ask for confirmation when needed, then execute.
    fn run_statements(
        &mut self,
        statements: Vec<tabula_sql::Statement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || statements.is_empty() {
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
        let mut warnings = Vec::new();
        let mut writes = 0;
        for s in statements {
            let analysis = tabula_sql::analyze(&s.text, dialect);
            if let Some(reason) = analysis.danger.as_ref().filter(|_| confirm_dangerous) {
                warnings.push(format!("• {reason}:  {}", one_line(&s.text, 70)));
            }
            if analysis.modifies {
                writes += 1;
            }
            plan.push(Planned {
                sql: s.text,
                offset: Some(s.range.start),
                kind: analysis.kind,
                cleanup: false,
                bind: Vec::new(),
            });
        }
        if production && writes > 0 && warnings.is_empty() {
            warnings.push(format!(
                "• {writes} statement(s) will modify a PRODUCTION database."
            ));
        }
        if warnings.is_empty() {
            return self.execute(plan, window, cx);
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
                    if let Err((error, offset_in_text)) = outcome {
                        this.report_error(&error, offset_in_text, &text_snapshot, window, cx);
                    }
                    this.results.update(cx, |r, cx| r.finish(cx));
                    this.running = None;
                    cx.notify();
                })
                .ok();
            }
        });
        self.running = Some(Running { stop, _task: task });
        cx.notify();
    }

    /// Save staged grid edits: one transaction (or a savepoint inside the
    /// open one), every UPDATE / DELETE must hit exactly one row.
    fn save_edits(
        &mut self,
        set_ix: usize,
        table: String,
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
                        let (table, changes) = (table.clone(), changes.clone());
                        this.update(cx, |c, cx| {
                            c.save_edits_now(set_ix, table, changes, window, cx)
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
        self.save_edits_now(set_ix, table, changes, window, cx);
    }

    fn save_edits_now(
        &mut self,
        set_ix: usize,
        table: String,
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
            let outcome = run_edits(this.clone(), source, changes, cx).await;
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
        self.running = Some(Running { stop, _task: task });
        cx.notify();
    }

    /// Show an error in the log and move the cursor to where it happened.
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

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.source.is_some();
        let running = self.running.is_some();
        let manual = self.tx_mode == TxMode::Manual;
        let switchable = connected && self.databases.read(cx).switchable();
        let locked = self.in_transaction || running;

        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .when(switchable, |this| {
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
            .child(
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
                    .on_click(cx.listener(|this, _, window, cx| this.run_statement(window, cx))),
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
            .child(
                Button::new("cancel")
                    .small()
                    .icon(IconName::Square)
                    .label("Cancel")
                    .tooltip(concat!("Cancel (", crate::primary_label!("."), ")"))
                    .disabled(!running)
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            )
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
            .child(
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
            .when(self.in_transaction, |this| {
                this.child(
                    div()
                        .ml_2()
                        .px_1p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().warning)
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().warning)
                        .child("TRANSACTION OPEN"),
                )
            })
    }
}

impl Render for ConsoleTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().size_full().child(self.render_header(cx)).child(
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
    }
}

/// Execute `plan` statement by statement. On failure, returns the error and
/// where in the editor text it happened (if known).
async fn run_plan(
    this: WeakEntity<ConsoleTab>,
    source: Arc<Source>,
    plan: Vec<Planned>,
    stop: Arc<AtomicBool>,
    cx: &mut AsyncWindowContext,
) -> Result<(), (Error, Option<usize>)> {
    let fail_at = |offset: Option<usize>| move |e: Error| (e, offset);

    // Open the session on first use.
    let existing = this
        .update(cx, |t, _| t.session.clone())
        .map_err(|_| (Error::Cancelled, None))?;
    let session = match existing {
        Some(s) => s,
        None => {
            this.update(cx, |t, cx| {
                t.results.update(cx, |r, cx| {
                    r.info(format!("Connecting to {}…", source.display_target()), cx)
                })
            })
            .ok();
            let database = this.update(cx, |t, _| t.database.clone()).ok().flatten();
            let (conn, version) = source
                .open_database(database)
                .await
                .map_err(fail_at(None))?;
            this.update(cx, |t, cx| {
                t.cancel = Some(conn.cancel_handle());
                t.session = Some(conn.clone());
                t.results
                    .update(cx, |r, cx| r.info(format!("New session: {version}"), cx));
            })
            .ok();
            conn
        }
    };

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
            let outcome = execute_bound(&this, &session, &planned.sql, &planned.bind, cx).await;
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

            if let StatementKind::Transaction(tx) = planned.kind {
                this.update(cx, |t, cx| {
                    match tx {
                        TxControl::Begin => t.in_transaction = true,
                        TxControl::Commit | TxControl::Rollback => t.in_transaction = false,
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
                    TxControl::Commit | TxControl::Rollback => t.in_transaction = false,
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
    let mut done = None;
    while let Some(event) = stream.next().await {
        let event = event?;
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
    Ok(done)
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
    changes: Vec<Change>,
    cx: &mut AsyncWindowContext,
) -> Result<Vec<(ChangeKind, Option<Row>)>, Error> {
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
