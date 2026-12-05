//! The main window: toolbar (data source), explorer (left), console tabs
//! (center) and the status bar.
//!
//! One data source is active at a time. The explorer and every console get
//! their own session on it, so a long query or an open transaction in one
//! console never blocks the others.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::{SavedConsole, SavedConsoles};
use tabula_core::{Connection, ConnectionConfig};

use crate::ai::{AiChat, AiChatEvent};
use crate::bookmarks::BookmarksPanel;
use crate::connection_manager::{Choice, ConnectionManager, ManagerEvent};
use crate::connections::{self, Connections, Source, environment_color};
use crate::console::{ConsoleEvent, ConsoleTab};
use crate::databases::Databases;
use crate::ddl_viewer::DdlViewerPanel;
use crate::diagram_view::DiagramPanel;
use crate::explorer::{Explorer, ExplorerEvent};
use crate::history::{HistoryEvent, HistoryPanel, QueryHistory};
use crate::server_monitor::ServerMonitorPanel;
use crate::settings::{self, SettingsEvent, SettingsPanel, settings};
use crate::tools::{ToolContext, ToolEvent, ToolTab};
use crate::{
    AddBookmark, AskAi, CancelQuery, CloseConsole, ExplainAnalyze, ExplainQuery, FormatSql,
    NewConsole, OpenSettings, RenameSymbol, RunScript, RunStatement, ShowHistory,
};

/// The window size is saved this long after the last resize.
const WINDOW_SAVE_DELAY: Duration = Duration::from_millis(1000);
/// Console text is saved this long after the last change.
const AUTOSAVE_DELAY: Duration = Duration::from_millis(800);

const WELCOME_SQL: &str = concat!(
    "-- Welcome to Tabula.\n",
    "-- Pick a connection in the toolbar (or create one with Connections).\n",
    "--   ",
    crate::primary_label!("Enter"),
    "        run the statement at the cursor (or the selection)\n",
    "--   ",
    crate::primary_label!("Shift+Enter"),
    "  run the whole script\n",
    "--   ",
    crate::primary_label!("."),
    "            cancel        ",
    crate::primary_label!("T"),
    " / ",
    crate::primary_label!("W"),
    "  new / close console\n",
    "--   Ctrl+Space        completion    ",
    crate::primary_label!("Alt+E"),
    "       query history\n\n",
    "SELECT 1 AS hello;\n",
);

type ConnectionSelect = SelectState<Vec<Choice<String>>>;

enum SourceState {
    Disconnected,
    Connecting(String),
    Connected {
        /// Configuration with secrets and the SSH tunnel, shared with the
        /// consoles (memory only).
        source: Arc<Source>,
        version: String,
        /// Session used by the explorer.
        meta: Arc<dyn Connection>,
    },
    Failed(String),
}

pub struct Workspace {
    connections: Entity<Connections>,
    conn_select: Entity<ConnectionSelect>,
    manager: Entity<ConnectionManager>,
    explorer: Entity<Explorer>,
    databases: Entity<Databases>,
    /// AI assistant docked on the right.
    ai: Entity<AiChat>,
    ai_open: bool,
    /// Scroll position of the tab strip, and the tab last scrolled into view.
    tab_scroll: ScrollHandle,
    tab_shown: std::cell::Cell<Option<usize>>,
    history: Entity<QueryHistory>,
    history_panel: Entity<HistoryPanel>,
    settings_panel: Entity<SettingsPanel>,
    window_save: Option<Task<()>>,
    consoles: Vec<Entity<ConsoleTab>>,
    active: usize,
    /// Open tool tabs (shown after the consoles).
    tools: Vec<ToolTab>,
    /// The open Bookmarks tab, refreshed when a bookmark is added.
    bookmarks_panel: Option<WeakEntity<BookmarksPanel>>,
    /// The tool tab shown instead of the active console.
    active_tool: Option<usize>,
    source: SourceState,
    autosave: Option<Task<()>>,
    /// Bumped on every connect / disconnect, so a watcher of an older
    /// connection stops instead of acting on the current one.
    conn_gen: u64,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let connections = cx.new(|_| Connections::load());
        let conn_select = cx.new(|cx| {
            let items = connection_choices(connections.read(cx));
            let selected = (!items.is_empty()).then(|| IndexPath::new(0));
            SelectState::new(items, selected, window, cx)
        });
        let manager = cx.new(|cx| ConnectionManager::new(connections.clone(), window, cx));
        let databases = cx.new(Databases::new);
        let explorer = cx.new(|cx| Explorer::new(databases.clone(), window, cx));
        let history = cx.new(QueryHistory::load);
        let history_panel = cx.new(|cx| HistoryPanel::new(history.clone(), window, cx));
        let settings_panel = cx.new(|cx| SettingsPanel::new(window, cx));
        let ai = cx.new(|cx| AiChat::new(window, cx));

        let subscriptions = vec![
            cx.subscribe_in(
                &settings_panel,
                window,
                |this, _, event: &SettingsEvent, window, cx| {
                    let SettingsEvent::Changed = event;
                    for console in this.consoles.clone() {
                        console.update(cx, |c, cx| c.apply_settings(window, cx));
                    }
                    cx.notify();
                },
            ),
            // "System" theme follows the desktop's light / dark switch.
            cx.observe_window_appearance(window, |_, window, cx| {
                settings::apply_appearance(window, cx);
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.schedule_window_save(window, cx);
            }),
            cx.subscribe_in(
                &explorer,
                window,
                |this, _, event: &ExplorerEvent, window, cx| {
                    match event {
                        ExplorerEvent::OpenTable {
                            database,
                            schema,
                            table,
                        } => this.open_table(database.clone(), schema, table, window, cx),
                        // Work in the picked database: switch the active console
                        // (the explorer and the assistant follow it; a console
                        // that refuses keeps them where they were).
                        ExplorerEvent::Focus(database) => {
                            this.active_tool = None;
                            this.focus_database(database.clone(), window, cx);
                        }
                        ExplorerEvent::Object(action) => {
                            crate::objects::handle(this, action.clone(), window, cx)
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &manager,
                window,
                |this, _, event: &ManagerEvent, window, cx| {
                    let ManagerEvent::Connect(config) = event;
                    window.close_dialog(cx);
                    this.select_connection(&config.id, window, cx);
                    this.connect_with(config.clone(), window, cx);
                },
            ),
            cx.subscribe_in(
                &history_panel,
                window,
                |this, _, event: &HistoryEvent, window, cx| {
                    window.close_dialog(cx);
                    let (sql, run) = match event {
                        HistoryEvent::Insert(sql) => (sql.clone(), false),
                        HistoryEvent::Run(sql) => (sql.clone(), true),
                    };
                    // A table data view has no editor to show the SQL in.
                    if this.active_console().read(cx).is_table_view() {
                        this.new_console(window, cx);
                    }
                    let console = this.active_console().clone();
                    console.update(cx, |c, cx| {
                        c.insert_statement(&sql, window, cx);
                        if run {
                            c.run_statement(window, cx);
                        }
                    });
                },
            ),
            cx.subscribe_in(
                &ai,
                window,
                |this, _, event: &AiChatEvent, window, cx| match event {
                    AiChatEvent::Insert { database, sql, run } => {
                        this.sql_to_database(database.clone(), sql.clone(), *run, window, cx)
                    }
                    AiChatEvent::OpenSettings => this.open_ai_settings(window, cx),
                    AiChatEvent::Close => {
                        this.ai_open = false;
                        cx.notify();
                    }
                },
            ),
            cx.observe_in(&connections, window, |this, connections, window, cx| {
                let items = connection_choices(connections.read(cx));
                let keep = this.conn_select.read(cx).selected_value().cloned();
                this.conn_select
                    .update(cx, |s, cx| s.set_items(items, window, cx));
                if let Some(id) = keep {
                    this.select_connection(&id, window, cx);
                }
                cx.notify();
            }),
        ];

        let mut this = Self {
            connections,
            conn_select,
            manager,
            explorer,
            databases,
            ai,
            ai_open: false,
            tab_scroll: ScrollHandle::new(),
            tab_shown: std::cell::Cell::new(None),
            history,
            history_panel,
            settings_panel,
            window_save: None,
            consoles: Vec::new(),
            active: 0,
            tools: Vec::new(),
            bookmarks_panel: None,
            active_tool: None,
            source: SourceState::Disconnected,
            autosave: None,
            conn_gen: 0,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this._subscriptions.push(cx.on_app_quit(|this, cx| {
            // A pending autosave would be lost on quit: write now.
            this.autosave = None;
            let saved = this.saved_consoles(cx);
            if let Err(e) = saved.save(&SavedConsoles::default_path()) {
                tracing::warn!("cannot save consoles: {e}");
            }
            async {}
        }));

        // Restore the consoles of the previous session.
        let saved = SavedConsoles::load(&SavedConsoles::default_path());
        for console in &saved.consoles {
            this.add_console(
                Some(console.title.clone()),
                &console.text,
                console.database.clone(),
                window,
                cx,
            );
            if let Some(table) = console.table.clone() {
                let as_console = settings(cx).query.open_tables_as_console;
                this.active_console()
                    .update(cx, |c, cx| match table.split_once('.') {
                        // Data views come back as data views (reloaded on connect).
                        Some((schema, name)) if !as_console => c.set_table_view(
                            schema,
                            name,
                            &console.filter,
                            &console.order,
                            window,
                            cx,
                        ),
                        _ => c.table = Some(table),
                    });
            }
            let connection = console.connection.clone();
            this.active_console()
                .update(cx, |c, _| c.connection = connection);
        }
        if this.consoles.is_empty() {
            this.add_console(None, WELCOME_SQL, None, window, cx);
        }
        this.active = saved.active.min(this.consoles.len() - 1);
        this.sync_focus(cx);

        if let Some(e) = cx.try_global::<settings::SettingsLoadError>() {
            let message = format!("Settings could not be read, defaults are in use: {}", e.0);
            cx.defer_in(window, move |_, window, cx| {
                window.push_notification(Notification::error(message), cx);
            });
        }

        // Developer shortcut: connect straight to a URL without saving it.
        if let Ok(url) = std::env::var("TABULA_DATABASE_URL") {
            cx.defer_in(
                window,
                move |this, window, cx| match ConnectionConfig::from_url(&url) {
                    Ok(config) => this.connect_with(config, window, cx),
                    Err(e) => {
                        this.source = SourceState::Failed(format!("TABULA_DATABASE_URL: {e}"))
                    }
                },
            );
        }
        this
    }

    // ----- consoles -------------------------------------------------------

    pub(crate) fn add_console(
        &mut self,
        title: Option<String>,
        text: &str,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The lowest free number, so table and tool tabs do not leave gaps.
        let title = title.unwrap_or_else(|| {
            let n = (1..)
                .find(|n| {
                    let name = format!("Console {n}");
                    !self
                        .consoles
                        .iter()
                        .any(|c| c.read(cx).title.as_ref() == name)
                })
                .unwrap_or(1);
            format!("Console {n}")
        });
        let (databases, history) = (self.databases.clone(), self.history.clone());
        let console =
            cx.new(|cx| ConsoleTab::new(title, text, database, databases, history, window, cx));
        if let SourceState::Connected { source, .. } = &self.source {
            let source = source.clone();
            console.update(cx, |c, cx| c.set_source(Some(source), cx));
        }
        self._subscriptions.push(cx.subscribe_in(
            &console,
            window,
            |this, console, event: &ConsoleEvent, window, cx| match event {
                ConsoleEvent::TextChanged => this.schedule_autosave(cx),
                ConsoleEvent::DatabaseChanged => {
                    if console == this.active_console() {
                        this.sync_focus(cx);
                    }
                }
                ConsoleEvent::OpenQuery {
                    title,
                    sql,
                    database,
                } => {
                    this.add_console(Some(title.clone()), "", None, window, cx);
                    let console = this.active_console().clone();
                    let (sql, database) = (sql.clone(), database.clone());
                    console.update(cx, |c, cx| {
                        c.set_database(database, window, cx);
                        c.insert_statement(&sql, window, cx);
                        c.run_sql(sql, window, cx);
                    });
                }
                ConsoleEvent::OpenInConsole { sql, database } => {
                    this.add_console(None, "", None, window, cx);
                    let console = this.active_console().clone();
                    let (sql, database) = (sql.clone(), database.clone());
                    console.update(cx, |c, cx| {
                        c.set_database(database, window, cx);
                        c.insert_statement(&sql, window, cx);
                    });
                    this.schedule_autosave(cx);
                }
                ConsoleEvent::ExportAll {
                    sql,
                    table,
                    database,
                } => this.open_export(sql.clone(), database.clone(), table.clone(), window, cx),
            },
        ));
        self._subscriptions
            .push(cx.observe(&console, |_, _, cx| cx.notify()));
        self.consoles.push(console);
        // A new console is shown, even when a tool tab was active.
        self.active_tool = None;
        self.active = self.consoles.len() - 1;
        self.schedule_autosave(cx);
        self.sync_focus(cx);
        cx.notify();
    }

    fn new_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_console(None, "", None, window, cx);
        self.active_console()
            .update(cx, |c, cx| c.focus_editor(window, cx));
    }

    pub(crate) fn active_console(&self) -> &Entity<ConsoleTab> {
        &self.consoles[self.active.min(self.consoles.len() - 1)]
    }

    /// `(title, text)` of every open console, in tab order.
    pub(crate) fn console_sources(&self, cx: &App) -> Vec<(String, String)> {
        self.consoles
            .iter()
            .map(|c| {
                let c = c.read(cx);
                (c.title.to_string(), c.text(cx))
            })
            .collect()
    }

    fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.active_tool = None;
        self.active = ix.min(self.consoles.len() - 1);
        self.schedule_autosave(cx);
        self.sync_focus(cx);
        cx.notify();
    }

    /// The explorer and the assistant follow the active console's database.
    fn sync_focus(&mut self, cx: &mut Context<Self>) {
        let database = self.active_console().read(cx).database();
        self.explorer
            .update(cx, |e, cx| e.follow_console(database.clone(), cx));
        let ctx = self.tool_context();
        self.ai.update(cx, |a, cx| a.set_target(ctx, database, cx));
    }

    /// Close a console, confirming first if it holds an open transaction.
    fn close_console(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(console) = self.consoles.get(ix).cloned() else {
            return;
        };
        if console.read(cx).in_transaction() {
            let this = cx.entity().downgrade();
            let title = console.read(cx).title.clone();
            window.open_alert_dialog(cx, move |alert, _, _| {
                let this = this.clone();
                let console = console.clone();
                alert
                    .ok_variant(ButtonVariant::Danger)
                    .title("Uncommitted transaction")
                    .description(format!(
                        "“{title}” has an open transaction. Closing it rolls the changes back."
                    ))
                    .show_cancel(true)
                    .ok_text("Roll back and close")
                    .on_ok(move |_, window, cx| {
                        let console = console.clone();
                        this.update(cx, |ws, cx| ws.remove_console(&console, window, cx))
                            .ok();
                        true
                    })
            });
        } else {
            self.remove_console(&console, window, cx);
        }
    }

    fn remove_console(
        &mut self,
        console: &Entity<ConsoleTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.consoles.iter().position(|c| c == console) else {
            return;
        };
        console.update(cx, |c, cx| c.set_source(None, cx)); // closes its session
        self.consoles.remove(ix);
        if self.consoles.is_empty() {
            self.add_console(None, "", None, window, cx);
        }
        if self.active >= ix && self.active > 0 {
            self.active -= 1;
        }
        self.activate(self.active, cx);
    }

    // ----- tools ----------------------------------------------------------

    /// What a tool needs to reach the connected server.
    pub fn tool_context(&self) -> Option<ToolContext> {
        match &self.source {
            SourceState::Connected { source, .. } => Some(ToolContext {
                source: source.clone(),
                databases: self.databases.clone(),
            }),
            _ => None,
        }
    }

    /// Show the tool tab `key`, creating it with `create` if it is not open.
    pub fn open_tool<V: Render + EventEmitter<ToolEvent>>(
        &mut self,
        key: impl Into<String>,
        title: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
        create: impl FnOnce(&mut Window, &mut Context<Self>) -> Entity<V>,
    ) {
        let key = key.into();
        if let Some(ix) = self.tools.iter().position(|t| t.key == key) {
            self.active_tool = Some(ix);
            cx.notify();
            return;
        }
        let view = create(window, cx);
        let tool_key = key.clone();
        let subscription = cx.subscribe_in(
            &view,
            window,
            move |this, _, event: &ToolEvent, window, cx| match event {
                ToolEvent::OpenInConsole { title, sql, run } => {
                    this.sql_to_console(title.clone(), sql.clone(), *run, window, cx);
                }
                ToolEvent::TitleChanged(title) => {
                    if let Some(tab) = this.tools.iter_mut().find(|t| t.key == tool_key) {
                        tab.title = title.clone();
                        cx.notify();
                    }
                }
            },
        );
        self.tools.push(ToolTab {
            key,
            title: title.into(),
            view: view.into(),
            _subscription: subscription,
        });
        self.active_tool = Some(self.tools.len() - 1);
        cx.notify();
    }

    fn close_tool(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.tools.len() {
            return;
        }
        self.tools.remove(ix);
        self.active_tool = match self.active_tool {
            Some(a) if a == ix => None,
            Some(a) if a > ix => Some(a - 1),
            other => other,
        };
        cx.notify();
    }

    /// The tool context, or a notification asking to connect first.
    fn require_tool_context(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ToolContext> {
        let ctx = self.tool_context();
        if ctx.is_none() {
            window.push_notification(Notification::warning("Connect to a database first."), cx);
        }
        ctx
    }

    /// AI assistant, seeded with the console's current statement.
    pub fn open_bookmarks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut created = None;
        self.open_tool("bookmarks", "Bookmarks", window, cx, |window, cx| {
            let panel = cx.new(|cx| BookmarksPanel::new(window, cx));
            created = Some(panel.downgrade());
            panel
        });
        if created.is_some() {
            self.bookmarks_panel = created;
        }
    }

    /// Ctrl+D: bookmark the active console's current statement.
    pub fn add_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let console = self.active_console().clone();
        console.update(cx, |c, cx| c.dismiss_overlays(cx));
        let Some(sql) = self.active_console().read(cx).current_statement(cx) else {
            window.push_notification(Notification::warning("No statement to bookmark."), cx);
            return;
        };
        let suggested: String = sql
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(40)
            .collect();
        let field = |value: String,
                     placeholder: &'static str,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let name = field(suggested, "name", window, cx);
        let folder = field(String::new(), "folder (optional)", window, cx);
        let tags = field(String::new(), "tags, comma separated", window, cx);
        let ws = cx.entity().downgrade();
        let (n, f, t) = (name.clone(), folder.clone(), tags.clone());
        let save = move |window: &mut Window, cx: &mut App| {
            let name = n.read(cx).value().trim().to_string();
            if name.is_empty() {
                return;
            }
            let folder = Some(f.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
            let bookmark = tabula_config::QueryBookmark {
                id: tabula_config::new_id(),
                name,
                folder,
                tags: crate::bookmarks::parse_tags(&t.read(cx).value()),
                sql: sql.clone(),
            };
            window.close_dialog(cx);
            let note = match crate::bookmarks::add(bookmark) {
                Ok(()) => Notification::success("Bookmark saved"),
                Err(e) => Notification::error(format!("Cannot save the bookmark: {e}")),
            };
            window.push_notification(note, cx);
            ws.update(cx, |ws, cx| {
                if let Some(panel) = ws.bookmarks_panel.as_ref().and_then(|p| p.upgrade()) {
                    panel.update(cx, |p, cx| p.reload(cx));
                }
            })
            .ok();
        };
        let focus = name.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let save = save.clone();
            dialog
                .title("Bookmark statement")
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(Input::new(&name).small())
                        .child(Input::new(&folder).small())
                        .child(Input::new(&tags).small()),
                )
                .footer(
                    h_flex().w_full().justify_end().child(
                        Button::new("bookmark-save")
                            .small()
                            .primary()
                            .label("Save")
                            .on_click(move |_, window, cx| save(window, cx)),
                    ),
                )
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |i, cx| i.focus(window, cx))
        });
    }

    /// Ctrl+I: show the assistant, seeded with the console's current
    /// statement (or focus its input).
    pub fn open_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .active_console()
            .read(cx)
            .current_statement(cx)
            .unwrap_or_default();
        // The shortcut toggles the panel when there is nothing to ask about.
        // and when the box already holds this statement (pressed again).
        let asked = self.ai.read(cx).input_text(cx);
        if self.ai_open && (text.trim().is_empty() || asked.trim() == text.trim()) {
            self.ai_open = false;
            cx.notify();
            return;
        }
        self.ai_open = true;
        self.sync_focus(cx);
        self.ai.update(cx, |a, cx| a.seed(text, window, cx));
        cx.notify();
    }

    /// Work in `database`: a plain console switches to it; a console opened
    /// for a table keeps its database (its SQL names that table), so another
    /// console of `database` is shown, or a new one is opened.
    fn focus_database(&mut self, database: String, window: &mut Window, cx: &mut Context<Self>) {
        let database = Some(database);
        let console = self.active_console().clone();
        if console.read(cx).table.is_none() {
            console.update(cx, |c, cx| c.set_database(database, window, cx));
        } else {
            let fits = |c: &Entity<ConsoleTab>, cx: &App| {
                let c = c.read(cx);
                c.table.is_none() && c.effective_database(cx) == database
            };
            match self.consoles.iter().position(|c| fits(c, cx)) {
                Some(ix) => self.activate(ix, cx),
                None => {
                    self.add_console(None, "", None, window, cx);
                    self.active_console()
                        .clone()
                        .update(cx, |c, cx| c.set_database(database, window, cx));
                }
            }
        }
        self.sync_focus(cx);
    }

    /// Put SQL from the assistant in a console of `database`: the active
    /// one when it works there, another one that does, or a new one.
    fn sql_to_database(
        &mut self,
        database: Option<String>,
        sql: String,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let uses = |c: &Entity<ConsoleTab>, cx: &App| c.read(cx).database() == database;
        if !uses(self.active_console(), cx) {
            match self.consoles.iter().position(|c| uses(c, cx)) {
                Some(ix) => self.activate(ix, cx),
                None => {
                    self.add_console(None, "", None, window, cx);
                    let console = self.active_console().clone();
                    let database = database.clone();
                    console.update(cx, |c, cx| c.set_database(database, window, cx));
                }
            }
        }
        self.sql_to_console(None, sql, run, window, cx);
    }

    /// DDL & DML viewer backed by the metadata catalog.
    pub fn open_ddl_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.require_tool_context(window, cx) else {
            return;
        };
        self.open_tool("ddl-viewer", "DDL Viewer", window, cx, move |window, cx| {
            cx.new(|cx| DdlViewerPanel::new(ctx, window, cx))
        });
    }

    /// ER Diagram reverse-engineered from the active schema.
    pub fn open_diagram(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.require_tool_context(window, cx) else {
            return;
        };
        // One diagram tab per database (each keeps its own layout).
        let database = self.explorer.read(cx).focus(cx);
        let default = self.databases.read(cx).default_name().map(str::to_owned);
        let database = database.filter(|d| Some(d) != default.as_ref());
        let (key, title) = match &database {
            Some(db) => (format!("er-diagram:{db}"), format!("ER Diagram · {db}")),
            None => ("er-diagram".to_owned(), "ER Diagram".to_owned()),
        };
        self.open_tool(key, title, window, cx, move |window, cx| {
            cx.new(|cx| DiagramPanel::new(ctx, database, window, cx))
        });
    }

    /// Server process monitor and query/session control.
    pub fn open_server_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.require_tool_context(window, cx) else {
            return;
        };
        self.open_tool(
            "server-monitor",
            "Server Monitor",
            window,
            cx,
            move |window, cx| cx.new(|cx| ServerMonitorPanel::new(ctx, window, cx)),
        );
    }

    /// SQL from a tool: into a new console named `title`, or the active one.
    fn sql_to_console(
        &mut self,
        title: Option<String>,
        sql: String,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match title {
            Some(title) => self.add_console(Some(title), "", None, window, cx),
            None => self.active_tool = None,
        }
        let console = self.active_console().clone();
        console.update(cx, |c, cx| {
            c.insert_statement(&sql, window, cx);
            if run {
                c.run_statement(window, cx);
            }
            c.focus_editor(window, cx);
        });
        cx.notify();
    }

    fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        self.autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            this.update(cx, |this, cx| this.save_consoles(cx)).ok();
        }));
    }

    fn save_consoles(&mut self, cx: &mut Context<Self>) {
        let saved = self.saved_consoles(cx);
        cx.background_spawn(async move {
            if let Err(e) = saved.save(&SavedConsoles::default_path()) {
                tracing::warn!("cannot save consoles: {e}");
            }
        })
        .detach();
    }

    fn saved_consoles(&self, cx: &App) -> SavedConsoles {
        SavedConsoles {
            active: self.active,
            consoles: self
                .consoles
                .iter()
                .map(|c| {
                    let c = c.read(cx);
                    SavedConsole {
                        title: c.title.to_string(),
                        text: c.text(cx),
                        database: c.database(),
                        table: c.table.clone(),
                        filter: c.table_filters(cx).map(|f| f.0).unwrap_or_default(),
                        order: c.table_filters(cx).map(|f| f.1).unwrap_or_default(),
                        connection: c.connection.clone(),
                    }
                })
                .collect(),
        }
    }

    // ----- data source ----------------------------------------------------

    fn select_connection(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = id.to_owned();
        self.conn_select
            .update(cx, |s, cx| s.set_selected_value(&id, window, cx));
    }

    fn open_manager(
        &mut self,
        id: Option<String>,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.manager.update(cx, |m, cx| {
            m.show(id, window, cx);
            if let Some(e) = error {
                m.set_status_error(e, cx);
            }
        });
        let manager = self.manager.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Connections")
                .w(px(900.))
                .child(manager.clone())
        });
    }

    /// Connect to the connection picked in the toolbar.
    fn connect_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.conn_select.read(cx).selected_value().cloned() else {
            return self.open_manager(None, None, window, cx);
        };
        let Some(config) = self.connections.read(cx).get(&id).cloned() else {
            return;
        };
        if config.kind.is_networked() && !config.remember_password {
            let msg = "Enter the password, then Save & Connect.".to_string();
            return self.open_manager(Some(id), Some(msg), window, cx);
        }
        let secrets = self.connections.read(cx).secrets();
        self.source = SourceState::Connecting(config.display_name());
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let resolved = connections::resolve_password(config, secrets).await;
            this.update_in(cx, |this, window, cx| match resolved {
                Ok(config) => this.connect_with(config, window, cx),
                Err(e) => {
                    this.source = SourceState::Failed(e.to_string());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn connect_with(
        &mut self,
        config: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disconnect_now(window, cx);
        // The toolbar picker shows saved connections: an unsaved one (a URL)
        // must not leave another connection looking selected.
        if config.id.is_empty() {
            self.conn_select
                .update(cx, |s, cx| s.set_selected_index(None, window, cx));
        }
        self.source = SourceState::Connecting(config.display_name());
        cx.notify();

        let trust = settings(cx).ssh.trust_new_hosts;
        cx.spawn_in(window, async move |this, cx| {
            let result = Source::establish(config, trust).await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(established) => {
                        let source = established.source;
                        let version = established.version;
                        let meta = established.conn;
                        tracing::info!("connected to {} ({version})", source.display_target());
                        if let Some(fingerprint) = established.new_host_key {
                            window.push_notification(
                                Notification::info(format!(
                                    "New SSH host {} trusted and remembered.\nKey: {fingerprint}",
                                    source.ssh_label().unwrap_or_default()
                                )),
                                cx,
                            );
                        }
                        this.databases.update(cx, |d, cx| {
                            d.set_source(Some((source.clone(), meta.clone())), cx)
                        });
                        this.explorer.update(cx, |e, cx| e.reset(cx));
                        let identity = source.identity();
                        for console in &this.consoles {
                            let source = source.clone();
                            console.update(cx, |c, cx| {
                                c.set_source(Some(source), cx);
                                // Restored data views show their rows again,
                                // but only on the connection they came from.
                                if c.shows_other_connection(&identity, cx) {
                                    c.note_other_connection(cx);
                                } else if c.needs_reload(cx) {
                                    c.refresh_table(window, cx);
                                }
                            });
                        }
                        // A new generation: watchers of the lost connection stop.
                        this.conn_gen += 1;
                        let config = ConnectionConfig::clone(&source);
                        this.watch_connection(meta.clone(), config, window, cx);
                        this.source = SourceState::Connected {
                            source,
                            version,
                            meta,
                        };
                        this.sync_focus(cx);
                    }
                    Err(e) => this.source = SourceState::Failed(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Watch the explorer's session without sending anything (so no server
    /// idle timer is reset). Once it is found closed (dropped SSH tunnel,
    /// server restart), the status bar says so and the connection is
    /// re-established, but only after no console holds an open transaction:
    /// reconnecting resets the consoles' sessions, and a transaction that is
    /// still alive must not be thrown away. Stops when the user disconnects
    /// or connects elsewhere.
    fn watch_connection(
        &mut self,
        meta: Arc<dyn Connection>,
        config: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(5);
        const ATTEMPTS: u32 = 12;
        let mut generation = self.conn_gen;
        cx.spawn_in(window, async move |this, cx| {
            while !meta.is_closed() {
                cx.background_executor().timer(EVERY).await;
                let current = this.update(cx, |this, _| this.conn_gen == generation);
                if !matches!(current, Ok(true)) {
                    return;
                }
            }
            tracing::info!("connection to {} lost", config.display_target());
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                return;
            }
            let mut attempts = 0;
            loop {
                cx.background_executor().timer(EVERY).await;
                let next = this.update_in(cx, |this, window, cx| {
                    if this.conn_gen != generation {
                        return false; // user action, or a reconnect succeeded
                    }
                    match this.source {
                        SourceState::Connecting(_) => return true,
                        SourceState::Connected { .. } | SourceState::Failed(_) => {}
                        SourceState::Disconnected => return false,
                    }
                    if attempts >= ATTEMPTS {
                        return false;
                    }
                    let busy = this.consoles.iter().any(|c| c.read(cx).in_transaction());
                    if busy {
                        return true; // wait until the console has noticed
                    }
                    attempts += 1;
                    tracing::info!("reconnecting (attempt {attempts})");
                    this.connect_with(config.clone(), window, cx);
                    generation = this.conn_gen;
                    true
                });
                if !matches!(next, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Disconnect, confirming first if a console holds an open transaction.
    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open: Vec<SharedString> = self
            .consoles
            .iter()
            .filter(|c| c.read(cx).in_transaction())
            .map(|c| c.read(cx).title.clone())
            .collect();
        if open.is_empty() {
            return self.disconnect_now(window, cx);
        }
        let this = cx.entity().downgrade();
        let names = open.join(", ");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .ok_variant(ButtonVariant::Danger)
                .title("Uncommitted transactions")
                .description(format!("Open transactions in {names} will be rolled back."))
                .show_cancel(true)
                .ok_text("Roll back and disconnect")
                .on_ok(move |_, window, cx| {
                    this.update(cx, |ws, cx| ws.disconnect_now(window, cx)).ok();
                    true
                })
        });
    }

    fn disconnect_now(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        for console in &self.consoles {
            console.update(cx, |c, cx| c.set_source(None, cx));
        }
        self.source = SourceState::Disconnected;
        self.conn_gen += 1;
        self.databases.update(cx, |d, cx| d.set_source(None, cx));
        self.explorer.update(cx, |e, cx| e.reset(cx));
        self.sync_focus(cx);
        cx.notify();
    }

    fn active_config(&self) -> Option<&ConnectionConfig> {
        match &self.source {
            SourceState::Connected { source, .. } => Some(source),
            _ => None,
        }
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_panel.update(cx, |p, cx| p.show(window, cx));
        self.open_settings_dialog(window, cx);
    }

    /// Settings, scrolled to the AI assistant section (from the assistant).
    fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_panel
            .update(cx, |p, cx| p.show_ai(window, cx));
        self.open_settings_dialog(window, cx);
    }

    fn open_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.settings_panel.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("Settings").w(px(640.)).child(panel.clone())
        });
    }

    /// Remember the window size (debounced) for the next start.
    fn schedule_window_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let maximized = window.is_maximized();
        let size = window.bounds().size;
        self.window_save = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(WINDOW_SAVE_DELAY).await;
            cx.update(|cx| {
                let mut current = settings(cx).clone();
                let (width, height) = match (maximized, current.window) {
                    // Keep the last normal size while maximized.
                    (true, Some(w)) => (w.width, w.height),
                    _ => (f32::from(size.width), f32::from(size.height)),
                };
                let state = tabula_config::WindowState {
                    width,
                    height,
                    maximized,
                };
                if current.window != Some(state) {
                    current.window = Some(state);
                    cx.set_global(settings::AppSettings(current));
                    settings::save_in_background(cx);
                }
            });
        }));
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection_id = self.active_config().map(|c| c.id.clone());
        self.history_panel
            .update(cx, |p, cx| p.show(connection_id, window, cx));
        let panel = self.history_panel.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Query History")
                .w(px(960.))
                .child(panel.clone())
        });
    }

    /// Show a table's rows: in the active console when it works in that
    /// database, otherwise in a new console switched to it.
    fn open_table(
        &mut self,
        database: Option<String>,
        schema: &str,
        table: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.source, SourceState::Connected { .. }) {
            return;
        }
        let meta = self.databases.read(cx).default_metadata();
        let meta = meta.read(cx);
        let sql = format!(
            "SELECT * FROM {}.{} LIMIT {}",
            meta.quote_ident(schema),
            meta.quote_ident(table),
            settings(cx).query.open_table_limit
        );
        let key = format!("{schema}.{table}");

        // Already open: bring its console back (a rerun could throw away
        // edits staged there), and fetch only if it shows nothing yet.
        let existing = self
            .consoles
            .iter()
            .position(|c| c.read(cx).opened_for(database.as_deref(), &key, cx));
        if let Some(ix) = existing {
            self.activate(ix, cx);
            let console = self.consoles[ix].clone();
            if !console.read(cx).has_results(cx) {
                console.update(cx, |c, cx| c.run_sql(sql, window, cx));
            }
            return;
        }

        // One console per table, named after it (`schema.table` when another
        // open table has the same name).
        let clash = self.consoles.iter().any(|c| {
            let c = c.read(cx);
            c.table
                .as_deref()
                .is_some_and(|k| k != key && k.rsplit('.').next() == Some(table))
        });
        let title = if clash { key.clone() } else { table.to_owned() };
        self.add_console(Some(title), "", None, window, cx);
        let console = self.active_console().clone();
        let as_console = settings(cx).query.open_tables_as_console;
        console.update(cx, |c, cx| {
            c.set_database(database, window, cx);
            if as_console {
                c.table = Some(key);
                c.insert_statement(&sql, window, cx);
                c.run_sql(sql, window, cx);
            } else {
                c.set_table_view(schema, table, "", "", window, cx);
                c.refresh_table(window, cx);
            }
        });
        self.schedule_autosave(cx);
    }

    // ----- rendering ------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connecting = matches!(self.source, SourceState::Connecting(_));
        let connected = matches!(self.source, SourceState::Connected { .. });
        let ai_open = self.ai_open;
        let has_saved = !self.connections.read(cx).list().is_empty();
        let accent = self
            .active_config()
            .and_then(|c| environment_color(c.environment, cx));
        let active_kind = self.active_config().map(|c| c.kind).or_else(|| {
            let id = self.conn_select.read(cx).selected_value()?;
            self.connections.read(cx).get(id).map(|c| c.kind)
        });

        h_flex()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .when_some(accent, |this, color| this.border_t_2().border_color(color))
            .child(
                h_flex()
                    .size_5()
                    .flex_shrink_0()
                    .justify_center()
                    .child(match active_kind {
                        Some(kind) => crate::assets::driver_icon(kind).size_4(),
                        None => gpui_kit::component::Icon::new(IconName::Database)
                            .size_4()
                            .text_color(cx.theme().muted_foreground),
                    }),
            )
            .child(
                div().w(px(280.)).child(
                    Select::new(&self.conn_select)
                        .small()
                        .placeholder(if has_saved {
                            "Choose a connection"
                        } else {
                            "No saved connections"
                        })
                        .disabled(connected || connecting),
                ),
            )
            .child(
                Button::new("connect")
                    .small()
                    .icon(if connected {
                        IconName::Unplug
                    } else {
                        IconName::Plug
                    })
                    .label(if connecting {
                        "Connecting…"
                    } else if connected {
                        "Disconnect"
                    } else {
                        "Connect"
                    })
                    .disabled(connecting)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if connected {
                            this.disconnect(window, cx);
                        } else {
                            this.connect_selected(window, cx);
                        }
                    })),
            )
            .child(
                Button::new("manage")
                    .small()
                    .ghost()
                    .icon(IconName::Database)
                    .label("Connections")
                    .tooltip("Add, edit or test saved connections")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let id = this.conn_select.read(cx).selected_value().cloned();
                        this.open_manager(id, None, window, cx);
                    })),
            )
            .child(div().w_px().h_5().mx_1().bg(cx.theme().border))
            .child(
                Button::new("history")
                    .small()
                    .ghost()
                    .icon(IconName::Clock)
                    .label("History")
                    .tooltip(concat!(
                        "Query history (",
                        crate::primary_label!("Alt+E"),
                        ")"
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.open_history(window, cx))),
            )
            .child({
                let ws = cx.entity().downgrade();
                Button::new("tools-menu")
                    .small()
                    .ghost()
                    .icon(IconName::LayoutDashboard)
                    .label("Tools")
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (label, open) in TOOL_ENTRIES {
                            let ws = ws.clone();
                            menu = menu.item(PopupMenuItem::new(*label).on_click(
                                move |_, window, cx| {
                                    ws.update(cx, |ws, cx| open(ws, window, cx)).ok();
                                },
                            ));
                        }
                        menu
                    })
            })
            .child(div().flex_1())
            .child(
                Button::new("ai")
                    .small()
                    .outline()
                    .selected(ai_open)
                    .icon(IconName::Sparkles)
                    .label("AI Assistant")
                    .tooltip(concat!(
                        "Ask AI about the current statement (",
                        crate::primary_label!("I"),
                        ")"
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.ai_open {
                            this.ai_open = false;
                            cx.notify();
                        } else {
                            this.open_ai(window, cx);
                        }
                    })),
            )
            .child(
                Button::new("settings")
                    .small()
                    .ghost()
                    .icon(IconName::Settings)
                    .tooltip(concat!("Settings (", crate::primary_label!(","), ")"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tabs = self.consoles.iter().enumerate().map(|(ix, console)| {
            let c = console.read(cx);
            let active = ix == self.active && self.active_tool.is_none();
            let marker = if c.is_running() {
                Some(("⟳", theme.muted_foreground))
            } else if c.in_transaction() {
                Some(("●", theme.warning))
            } else {
                None
            };
            h_flex()
                .id(("console-tab", ix))
                .gap_1()
                .pl_3()
                .pr_1()
                .py_1()
                .text_sm()
                .cursor_pointer()
                .border_r_1()
                .border_color(theme.border)
                .when(active, |this| this.bg(theme.background).font_semibold())
                .when(!active, |this| this.text_color(theme.muted_foreground))
                .when_some(marker, |this, (m, color)| {
                    this.child(div().text_color(color).child(m))
                })
                .child(c.title.clone())
                .child(
                    Button::new(("close-console", ix))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_console(ix, window, cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.activate(ix, cx)))
        });
        let console_active = self.active_tool.is_none();
        let tabs = tabs.map(move |tab| tab.when(!console_active, |t| t.font_normal()));
        let tool_tabs = self.tools.iter().enumerate().map(|(ix, tool)| {
            let active = self.active_tool == Some(ix);
            h_flex()
                .id(("tool-tab", ix))
                .gap_1()
                .pl_3()
                .pr_1()
                .py_1()
                .text_sm()
                .cursor_pointer()
                .border_r_1()
                .border_color(theme.border)
                .when(active, |this| this.bg(theme.background).font_semibold())
                .when(!active, |this| this.text_color(theme.muted_foreground))
                .child(tool.title.clone())
                .child(
                    Button::new(("close-tool", ix))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tool(ix, cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_tool = Some(ix);
                    cx.notify();
                }))
        });

        // Bring a newly active tab into view (it may be past the right edge).
        let active_tab = match self.active_tool {
            Some(t) => self.consoles.len() + t,
            None => self.active,
        };
        if self.tab_shown.replace(Some(active_tab)) != Some(active_tab) {
            self.tab_scroll.scroll_to_item(active_tab);
        }

        h_flex()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .min_w_0()
            .child(
                h_flex()
                    .id("console-tabs")
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(tabs.map(|t| t.flex_shrink_0()))
                    .children(tool_tabs.map(|t| t.flex_shrink_0())),
            )
            .child(
                Button::new("new-console")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .tooltip(concat!("New console (", crate::primary_label!("T"), ")"))
                    .on_click(cx.listener(|this, _, window, cx| this.new_console(window, cx))),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut badges: Vec<(String, Hsla)> = Vec::new();
        let (text, color): (String, Hsla) = match &self.source {
            SourceState::Disconnected => ("Disconnected".into(), theme.muted_foreground),
            SourceState::Connecting(name) => {
                (format!("Connecting to {name}…"), theme.muted_foreground)
            }
            SourceState::Connected {
                source,
                version,
                meta,
            } => {
                let config: &ConnectionConfig = source;
                let target = crate::console::target_in(
                    config,
                    self.active_console().read(cx).database().as_deref(),
                );
                if let Some(ssh) = source.ssh_label() {
                    badges.push((format!("SSH {ssh}"), theme.info));
                }
                if let Some(color) = environment_color(config.environment, cx) {
                    badges.push((config.environment.to_string().to_uppercase(), color));
                }
                if config.read_only {
                    badges.push(("READ-ONLY".into(), theme.muted_foreground));
                }
                // An unnamed connection's name is its target: say it once.
                let text = if config.name.trim().is_empty() {
                    format!("● {target} — {version}")
                } else {
                    format!("● {} — {} — {version}", config.display_name(), target)
                };
                if meta.is_closed() {
                    let text = format!(
                        "● {} — connection lost; reconnecting…",
                        config.display_name()
                    );
                    (text, theme.warning)
                } else {
                    (text, theme.success)
                }
            }
            SourceState::Failed(e) => (format!("Connection failed: {e}"), theme.danger),
        };
        h_flex()
            .gap_2()
            .px_3()
            .py_1()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .text_xs()
            .children(badges.into_iter().map(|(label, color)| {
                div()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(color)
                    .text_color(color)
                    .font_semibold()
                    .child(label)
            }))
            .child(div().text_color(color).truncate().child(text))
    }
}

type OpenTool = fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

/// Entries of the toolbar's Tools menu.
const TOOL_ENTRIES: &[(&str, OpenTool)] = &[
    ("DDL Viewer", Workspace::open_ddl_viewer),
    ("Table Designer", crate::table_designer::open_new_table),
    ("ER Diagram", Workspace::open_diagram),
    (
        "Query Builder",
        crate::query_builder_view::open_query_builder,
    ),
    ("Server Monitor", Workspace::open_server_monitor),
    ("Bookmarks", Workspace::open_bookmarks),
    ("Schema Compare", Workspace::open_schema_compare),
    ("Data Compare", Workspace::open_data_compare),
    ("SQL Diff", Workspace::open_sql_diff),
    ("Import Data…", Workspace::open_import),
    ("Export Data…", Workspace::open_export_tool),
    ("Data Transfer", Workspace::open_data_transfer),
];

fn connection_choices(connections: &Connections) -> Vec<Choice<String>> {
    connections
        .list()
        .into_iter()
        .map(|c| {
            let title = match &c.group {
                Some(group) => format!("{group} / {}", c.display_name()),
                None => c.display_name(),
            };
            Choice::new(c.id.clone(), title)
        })
        .collect()
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyView = match self.active_tool.and_then(|ix| self.tools.get(ix)) {
            Some(tool) => tool.view.clone(),
            None => self.active_console().clone().into(),
        };
        v_flex()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.run_statement(window, cx));
            }))
            .on_action(cx.listener(|this, _: &RunScript, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.run_script(window, cx));
            }))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.cancel(cx));
            }))
            .on_action(cx.listener(|this, _: &NewConsole, window, cx| this.new_console(window, cx)))
            .on_action(
                cx.listener(|this, _: &ShowHistory, window, cx| this.open_history(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)),
            )
            .on_action(cx.listener(
                |this, _: &CloseConsole, window, cx| match this.active_tool {
                    Some(ix) => this.close_tool(ix, cx),
                    None => this.close_console(this.active, window, cx),
                },
            ))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.format_sql(window, cx));
            }))
            .on_action(cx.listener(|this, _: &RenameSymbol, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.rename_symbol(window, cx));
            }))
            .on_action(cx.listener(|this, _: &AskAi, window, cx| this.open_ai(window, cx)))
            .on_action(
                cx.listener(|this, _: &AddBookmark, window, cx| this.add_bookmark(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ExplainAnalyze, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.explain_analyze(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ExplainQuery, window, cx| {
                this.active_console()
                    .clone()
                    .update(cx, |c, cx| c.explain_statement(window, cx));
            }))
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("main")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .size_range(px(160.)..px(600.))
                                .child(self.explorer.clone()),
                        )
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .child(self.render_tabs(cx))
                                    .child(div().flex_1().min_h_0().child(content)),
                            ),
                        )
                        .when(self.ai_open, |this| {
                            this.child(
                                resizable_panel()
                                    .size(px(360.))
                                    .size_range(px(280.)..px(720.))
                                    .child(self.ai.clone()),
                            )
                        }),
                ),
            )
            .child(self.render_status_bar(cx))
    }
}
