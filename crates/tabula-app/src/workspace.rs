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
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::{SavedConsole, SavedConsoles};
use tabula_core::{Connection, ConnectionConfig};

use crate::ai::{AiMode, AiPanel};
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
    "-- Pick a connection in the toolbar (or create one with Connections…).\n",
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
        _meta: Arc<dyn Connection>,
    },
    Failed(String),
}

pub struct Workspace {
    connections: Entity<Connections>,
    conn_select: Entity<ConnectionSelect>,
    manager: Entity<ConnectionManager>,
    explorer: Entity<Explorer>,
    databases: Entity<Databases>,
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
    next_console_number: usize,
    source: SourceState,
    autosave: Option<Task<()>>,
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
                        // Work in the focused database: switch the active console.
                        ExplorerEvent::Focus(Some(database)) => {
                            let database = Some(database.clone());
                            this.active_console()
                                .clone()
                                .update(cx, |c, cx| c.set_database(database, window, cx));
                        }
                        ExplorerEvent::Focus(None) => {}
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
                    let console = this.active_console().clone();
                    console.update(cx, |c, cx| {
                        c.insert_statement(&sql, window, cx);
                        if run {
                            c.run_statement(window, cx);
                        }
                    });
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
            history,
            history_panel,
            settings_panel,
            window_save: None,
            consoles: Vec::new(),
            active: 0,
            tools: Vec::new(),
            bookmarks_panel: None,
            active_tool: None,
            next_console_number: 1,
            source: SourceState::Disconnected,
            autosave: None,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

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
                this.active_console()
                    .update(cx, |c, _| c.table = Some(table));
            }
        }
        if this.consoles.is_empty() {
            this.add_console(None, WELCOME_SQL, None, window, cx);
        }
        this.active = saved.active.min(this.consoles.len() - 1);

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
        let title = title.unwrap_or_else(|| format!("Console {}", self.next_console_number));
        self.next_console_number += 1;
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
            |this, _, event: &ConsoleEvent, window, cx| match event {
                ConsoleEvent::TextChanged => this.schedule_autosave(cx),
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
        cx.notify();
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
            self.next_console_number = 1;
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
                        .child(Input::new(&name))
                        .child(Input::new(&folder))
                        .child(Input::new(&tags)),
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

    pub fn open_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.require_tool_context(window, cx) else {
            return;
        };
        let text = self
            .active_console()
            .read(cx)
            .current_statement(cx)
            .unwrap_or_default();
        let mode = if text.is_empty() {
            AiMode::Generate
        } else {
            AiMode::Explain
        };
        self.open_tool("ai", "AI Assistant", window, cx, move |window, cx| {
            cx.new(|cx| AiPanel::new(ctx, mode, text, window, cx))
        });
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
        self.open_tool("er-diagram", "ER Diagram", window, cx, move |window, cx| {
            cx.new(|cx| DiagramPanel::new(ctx, window, cx))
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
        let saved = SavedConsoles {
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
                    }
                })
                .collect(),
        };
        cx.background_spawn(async move {
            if let Err(e) = saved.save(&SavedConsoles::default_path()) {
                tracing::warn!("cannot save consoles: {e}");
            }
        })
        .detach();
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
                        for console in &this.consoles {
                            let source = source.clone();
                            console.update(cx, |c, cx| c.set_source(Some(source), cx));
                        }
                        this.source = SourceState::Connected {
                            source,
                            version,
                            _meta: meta,
                        };
                    }
                    Err(e) => this.source = SourceState::Failed(e.to_string()),
                }
                cx.notify();
            })
            .ok();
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
        self.databases.update(cx, |d, cx| d.set_source(None, cx));
        self.explorer.update(cx, |e, cx| e.reset(cx));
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
        console.update(cx, |c, cx| {
            c.table = Some(key);
            c.set_database(database, window, cx);
            c.insert_statement(&sql, window, cx);
            c.run_sql(sql, window, cx);
        });
        self.schedule_autosave(cx);
    }

    // ----- rendering ------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connecting = matches!(self.source, SourceState::Connecting(_));
        let connected = matches!(self.source, SourceState::Connected { .. });
        let has_saved = !self.connections.read(cx).list().is_empty();
        let accent = self
            .active_config()
            .and_then(|c| environment_color(c.environment, cx));

        h_flex()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .when_some(accent, |this, color| this.border_t_2().border_color(color))
            .child(div().font_semibold().child("Tabula"))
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
            .child(
                Button::new("manage")
                    .small()
                    .ghost()
                    .icon(IconName::Database)
                    .label("Connections…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let id = this.conn_select.read(cx).selected_value().cloned();
                        this.open_manager(id, None, window, cx);
                    })),
            )
            .child({
                let ws = cx.entity().downgrade();
                Button::new("tools-menu")
                    .small()
                    .ghost()
                    .icon(IconName::LayoutDashboard)
                    .label("Tools")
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

        h_flex()
            .id("console-tabs")
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .children(tabs)
            .children(tool_tabs)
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
                source, version, ..
            } => {
                let config: &ConnectionConfig = source;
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
                    format!("● {} — {version}", config.display_target())
                } else {
                    format!(
                        "● {} — {} — {version}",
                        config.display_name(),
                        config.display_target()
                    )
                };
                (text, theme.success)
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
    ("AI Assistant", Workspace::open_ai),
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
                        ),
                ),
            )
            .child(self.render_status_bar(cx))
    }
}
