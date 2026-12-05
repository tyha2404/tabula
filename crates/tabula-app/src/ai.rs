//! AI Assistant: a chat panel docked on the right of the workspace.
//!
//! The assistant always talks about one database: the one the active
//! console works in (the one focused in the explorer). Each database has
//! its own conversation, so follow-up questions keep their context and
//! switching database switches conversation. Before a question is sent the
//! schemas of that database are loaded; only metadata (tables, columns,
//! keys) is sent, never row data, and the tables most relevant to the
//! conversation are picked when the database is large.
//!
//! Answers stream in. Generated SQL is shown with its safety check and only
//! goes to a console of the same database when the user clicks Insert or
//! Run.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use futures::{FutureExt as _, StreamExt as _};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_ai::{AiConfig, AiContext, AiError, AiProvider, Answer, Exchange, Task as AiTask};
use tabula_config::{AiProviderChoice, KeyringSecrets, SecretStore};
use tabula_core::{DriverKind, Environment, Error};
use tabula_sql::{AiSqlValidation, Catalog, Dialect, SchemaContext};

use crate::connection_manager::Choice;
use crate::explorer::is_system_schema;
use crate::metadata::MetaStatus;
use crate::settings::settings;
use crate::tools::ToolContext;

/// Tables sent with a question at most.
const MAX_CONTEXT_TABLES: usize = 150;
/// How long a question waits for the database's schemas to load.
const SCHEMA_WAIT: Duration = Duration::from_secs(15);
/// Earlier text that steers the choice of tables (question and SQL of the
/// last turns).
const HINT_TURNS: usize = 3;

pub fn provider_from_choice(choice: AiProviderChoice) -> AiProvider {
    match choice {
        AiProviderChoice::Anthropic => AiProvider::Anthropic,
        AiProviderChoice::Google => AiProvider::Google,
        AiProviderChoice::Openai => AiProvider::OpenAi,
        AiProviderChoice::Local => AiProvider::Local,
    }
}

/// The API key for `provider`: keychain first, then provider env vars. Blocking.
pub fn stored_key(provider: AiProvider) -> Option<String> {
    KeyringSecrets::new()
        .get(provider.keychain_id())
        .ok()
        .flatten()
        .or_else(|| {
            provider
                .env_vars()
                .iter()
                .find_map(|var| std::env::var(var).ok())
        })
        .filter(|k| !k.trim().is_empty())
}

/// Save the key for `provider` (empty: delete it). Blocking.
pub fn store_key(provider: AiProvider, key: &str) -> Result<(), String> {
    let store = KeyringSecrets::new();
    let id = provider.keychain_id();
    if key.is_empty() {
        store.delete(id)
    } else {
        store.set(id, key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiMode {
    Generate,
    Explain,
    Fix,
    Optimize,
    ReviewSafety,
    ToPostgres,
    ToMySql,
    ToSqlite,
}

impl AiMode {
    const ALL: [AiMode; 8] = [
        AiMode::Generate,
        AiMode::Explain,
        AiMode::Fix,
        AiMode::Optimize,
        AiMode::ReviewSafety,
        AiMode::ToPostgres,
        AiMode::ToMySql,
        AiMode::ToSqlite,
    ];

    fn label(self) -> &'static str {
        match self {
            AiMode::Generate => "Ask / write SQL",
            AiMode::Explain => "Explain query",
            AiMode::Fix => "Fix an error",
            AiMode::Optimize => "Optimize query",
            AiMode::ReviewSafety => "Review Prod safety",
            AiMode::ToPostgres => "Convert to PostgreSQL",
            AiMode::ToMySql => "Convert to MySQL",
            AiMode::ToSqlite => "Convert to SQLite",
        }
    }

    fn placeholder(self, database: &str) -> String {
        match self {
            AiMode::Generate => {
                format!("Ask about {database}… (Enter to send, Shift+Enter for a new line)")
            }
            AiMode::Fix => "Paste the failing query…".to_owned(),
            _ => "Paste the SQL…".to_owned(),
        }
    }

    /// The task for `text` (and `error` in Fix mode).
    fn task(self, text: String, error: String) -> AiTask {
        match self {
            AiMode::Generate => AiTask::GenerateSql { question: text },
            AiMode::Explain => AiTask::Explain { sql: text },
            AiMode::Fix => AiTask::FixError { sql: text, error },
            AiMode::Optimize => AiTask::Optimize {
                sql: text,
                plan: None,
            },
            AiMode::ReviewSafety => AiTask::ReviewSafety { sql: text },
            AiMode::ToPostgres => AiTask::ConvertDialect {
                sql: text,
                to: Dialect::Postgres,
            },
            AiMode::ToMySql => AiTask::ConvertDialect {
                sql: text,
                to: Dialect::MySql,
            },
            AiMode::ToSqlite => AiTask::ConvertDialect {
                sql: text,
                to: Dialect::Sqlite,
            },
        }
    }
}

/// What the chat asks of the workspace.
#[derive(Debug, Clone)]
pub enum AiChatEvent {
    /// Put `sql` in a console of `database`, optionally running it.
    Insert {
        database: Option<String>,
        sql: String,
        run: bool,
    },
    OpenSettings,
    Close,
}

/// One question and its answer.
struct Turn {
    mode: AiMode,
    /// What the user typed.
    question: String,
    error_text: String,
    /// The user message as sent (kept for follow-ups).
    sent: String,
    answer: String,
    sql: Option<String>,
    validation: Option<AiSqlValidation>,
    model: Option<String>,
    /// Why the answer failed.
    failed: Option<String>,
    running: bool,
    /// Tables sent / tables in the database.
    tables: (usize, usize),
}

#[derive(Default)]
struct Conversation {
    turns: Vec<Turn>,
}

impl Conversation {
    /// Finished turns, for the next request.
    fn history(&self) -> Vec<Exchange> {
        self.turns
            .iter()
            .filter(|t| !t.running && t.failed.is_none() && !t.answer.is_empty())
            .map(|t| Exchange {
                user: t.sent.clone(),
                assistant: t.answer.clone(),
            })
            .collect()
    }

    /// Text that tells which tables matter: the last questions and SQL.
    fn hints(&self, question: &str) -> String {
        let mut hints = question.to_owned();
        for t in self.turns.iter().rev().take(HINT_TURNS) {
            hints.push('\n');
            hints.push_str(&t.question);
            if let Some(sql) = &t.sql {
                hints.push('\n');
                hints.push_str(sql);
            }
        }
        hints
    }
}

/// The running request: which conversation and turn it fills.
struct Running {
    key: String,
    turn: usize,
    _task: Task<()>,
}

pub struct AiChat {
    ctx: Option<ToolContext>,
    /// Database the active console works in (`None`: the default).
    database: Option<String>,
    conversations: HashMap<String, Conversation>,
    mode: Entity<SelectState<Vec<Choice<AiMode>>>>,
    input: Entity<TextareaState>,
    error: Entity<TextareaState>,
    running: Option<Running>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AiChatEvent> for AiChat {}

impl AiChat {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = cx.new(|cx| {
            let items = AiMode::ALL
                .iter()
                .map(|m| Choice::new(*m, m.label()))
                .collect();
            SelectState::new(items, Some(IndexPath::new(0)), window, cx)
        });
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .submit_on_enter(true)
                .auto_grow(2, 10)
        });
        let error = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .placeholder("Error message from the server")
        });
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.send(window, cx);
                }
            }),
            cx.observe(&mode, |_, _, cx| cx.notify()),
        ];
        Self {
            ctx: None,
            database: None,
            conversations: HashMap::new(),
            mode,
            input,
            error,
            running: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Point the chat at the connected server (or none) and the active
    /// console's database.
    pub fn set_target(
        &mut self,
        ctx: Option<ToolContext>,
        database: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let same_source = match (&self.ctx, &ctx) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.source, &b.source),
            (None, None) => true,
            _ => false,
        };
        if !same_source {
            // A request for the old connection is dropped with it.
            self.running = None;
            self.conversations.retain(|_, c| {
                c.turns.iter_mut().for_each(|t| t.running = false);
                true
            });
        }
        self.ctx = ctx;
        self.database = database;
        cx.notify();
    }

    /// Start a question from a console: `sql` goes in the box with the
    /// matching mode (Explain for a statement, Ask otherwise).
    pub fn seed(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let mode = if sql.trim().is_empty() {
            AiMode::Generate
        } else {
            AiMode::Explain
        };
        if !sql.trim().is_empty() {
            self.input.update(cx, |i, cx| i.set_value(sql, window, cx));
        }
        let ix = AiMode::ALL.iter().position(|m| *m == mode).unwrap_or(0);
        self.mode.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(ix)), window, cx)
        });
        self.input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    fn mode(&self, cx: &App) -> AiMode {
        self.mode
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(AiMode::Generate)
    }

    /// The database shown to the user.
    fn database_name(&self, cx: &App) -> String {
        self.database
            .clone()
            .or_else(|| {
                let ctx = self.ctx.as_ref()?;
                ctx.databases.read(cx).default_name().map(str::to_owned)
            })
            .unwrap_or_else(|| match self.ctx.as_ref().map(|c| c.kind()) {
                Some(DriverKind::Sqlite) => "this SQLite file".to_owned(),
                _ => "this database".to_owned(),
            })
    }

    /// Conversation key: connection + database.
    fn key(&self, _cx: &App) -> Option<String> {
        let ctx = self.ctx.as_ref()?;
        // `None` is the default database whatever its name, so the key does
        // not change when that name arrives after the first question.
        let db = self.database.clone().unwrap_or_default();
        Some(format!("{}\u{1f}{db}", ctx.source.id))
    }

    /// Text in the question box.
    pub fn input_text(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    fn config(&self, cx: &App) -> AiConfig {
        let s = &settings(cx).ai;
        let provider = provider_from_choice(s.provider);
        let model = if s.model.trim().is_empty() {
            provider.default_model().to_owned()
        } else {
            s.model.clone()
        };
        let base_url = std::env::var("TABULA_AI_BASE_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| (!s.base_url.trim().is_empty()).then(|| s.base_url.clone()))
            .unwrap_or_else(|| provider.default_base_url().to_owned());
        AiConfig {
            enabled: s.enabled,
            provider,
            api_key: None, // read off the UI thread when sending
            model,
            effort: s.effort.clone(),
            base_url,
            allow_production: s.allow_production,
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // One request at a time.
        if self.running.is_some() {
            return;
        }
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let mode = self.mode(cx);
        let error_text = self.error.read(cx).value().trim().to_string();
        if self.ask(mode, text, error_text, window, cx) {
            self.input.update(cx, |i, cx| i.set_value("", window, cx));
            if mode == AiMode::Fix {
                self.error.update(cx, |i, cx| i.set_value("", window, cx));
            }
        }
    }

    /// Ask again a turn that failed or was stopped.
    fn retry(&mut self, turn: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(key) = self.key(cx) else {
            return;
        };
        let Some(conversation) = self.conversations.get_mut(&key) else {
            return;
        };
        if turn >= conversation.turns.len() {
            return;
        }
        let old = conversation.turns.remove(turn);
        self.ask(old.mode, old.question, old.error_text, window, cx);
    }

    /// Add a turn and start answering it. `false` when nothing was sent
    /// (the reason is shown in the panel).
    fn ask(
        &mut self,
        mode: AiMode,
        text: String,
        error_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(ctx), Some(key)) = (self.ctx.clone(), self.key(cx)) else {
            return false;
        };
        let mut config = self.config(cx);
        let production = ctx.source.environment == Environment::Production;
        // Settings are checked before the key is even read: a disabled
        // assistant sends nothing.
        let probe = AiContext {
            dialect: ctx.dialect(),
            database: None,
            schema: String::new(),
            production,
        };
        if let Err(e) = tabula_ai::check_allowed(
            &AiConfig {
                api_key: Some("-".into()),
                ..config.clone()
            },
            &probe,
        ) {
            window.push_notification(Notification::warning(e.to_string()), cx);
            return false;
        }

        let task = mode.task(text.clone(), error_text.clone());
        let conversation = self.conversations.entry(key.clone()).or_default();
        let history = conversation.history();
        let hints = conversation.hints(&text);
        conversation.turns.push(Turn {
            mode,
            question: text,
            error_text,
            sent: String::new(),
            answer: String::new(),
            sql: None,
            validation: None,
            model: None,
            failed: None,
            running: true,
            tables: (0, 0),
        });
        let turn = conversation.turns.len() - 1;
        self.scroll.scroll_to_bottom();
        cx.notify();

        let database = self.database.clone();
        let database_name = self.database_name(cx);
        let kind = ctx.kind();
        let send_schema = settings(cx).ai.send_schema;
        let task_key = key.clone();
        let job = cx.spawn_in(window, async move |this, cx| {
            // 1. The database's schemas, loaded if needed.
            let schema = if send_schema {
                load_schema_context(&ctx, database.as_deref(), kind, &hints, cx).await
            } else {
                SchemaContext::default()
            };
            let ai_ctx = AiContext {
                dialect: ctx.dialect(),
                database: Some(database_name),
                schema: schema.text.clone(),
                production,
            };
            let sent = tabula_ai::build_prompt(&task, &ai_ctx, &history).user;
            this.update(cx, |this, cx| {
                if let Some(t) = this.turn_mut(&task_key, turn) {
                    t.sent = sent;
                    t.tables = (schema.tables_sent, schema.tables_total);
                }
                cx.notify();
            })
            .ok();

            // 2. The request, streamed.
            let provider = config.provider;
            let (tx, mut rx) = mpsc::unbounded::<String>();
            let request = crate::runtime::run(async move {
                config.api_key = tokio::task::spawn_blocking(move || stored_key(provider))
                    .await
                    .map_err(|e| Error::Connect(e.to_string()))?;
                tabula_ai::ask_with_history(&config, &ai_ctx, &history, &task, |text| {
                    tx.unbounded_send(text.to_owned()).ok();
                })
                .await
                .map_err(|e: AiError| Error::Connect(e.to_string()))
            });
            let mut request = std::pin::pin!(request.fuse());
            let result = loop {
                futures::select_biased! {
                    text = rx.next() => if let Some(text) = text {
                        this.update(cx, |this, cx| this.append(&task_key, turn, &text, cx)).ok();
                    },
                    result = request.as_mut() => break result,
                }
            };
            // Text that arrived just before the end.
            while let Ok(text) = rx.try_recv() {
                this.update(cx, |this, cx| this.append(&task_key, turn, &text, cx))
                    .ok();
            }
            this.update(cx, |this, cx| this.finish(&task_key, turn, result, cx))
                .ok();
        });
        self.running = Some(Running {
            key,
            turn,
            _task: job,
        });
        true
    }

    fn turn_mut(&mut self, key: &str, turn: usize) -> Option<&mut Turn> {
        self.conversations.get_mut(key)?.turns.get_mut(turn)
    }

    fn append(&mut self, key: &str, turn: usize, text: &str, cx: &mut Context<Self>) {
        if let Some(t) = self.turn_mut(key, turn) {
            t.answer.push_str(text);
            self.scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    fn finish(
        &mut self,
        key: &str,
        turn: usize,
        result: Result<Answer, Error>,
        cx: &mut Context<Self>,
    ) {
        if let Some(t) = self.turn_mut(key, turn) {
            t.running = false;
            match result {
                Ok(answer) => {
                    t.answer = answer.text;
                    t.sql = answer.sql;
                    t.validation = answer.validation;
                    t.model = answer.model;
                }
                Err(e) => {
                    tracing::warn!("AI request failed: {e}");
                    t.failed = Some(friendly_error(&e.to_string()));
                }
            }
        }
        self.running = None;
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(running) = self.running.take()
            && let Some(t) = self.turn_mut(&running.key, running.turn)
        {
            t.running = false;
            if t.answer.is_empty() {
                t.failed = Some("Stopped.".into());
            }
        }
        cx.notify();
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.key(cx) {
            if self.running.as_ref().is_some_and(|r| r.key == key) {
                self.running = None;
            }
            self.conversations.remove(&key);
        }
        cx.notify();
    }

    fn insert(&mut self, sql: String, run: bool, cx: &mut Context<Self>) {
        cx.emit(AiChatEvent::Insert {
            database: self.database.clone(),
            sql,
            run,
        });
    }
}

/// Load the schemas `database` needs (waiting up to [`SCHEMA_WAIT`]) and
/// describe them, most relevant tables first.
async fn load_schema_context(
    ctx: &ToolContext,
    database: Option<&str>,
    kind: DriverKind,
    hints: &str,
    cx: &mut AsyncWindowContext,
) -> SchemaContext {
    let meta = ctx.databases.update(cx, |d, cx| d.metadata(database, cx));
    // MySQL databases are schemas of one shared catalog.
    let only = match kind {
        DriverKind::MySql => database.map(str::to_owned).or_else(|| {
            ctx.databases
                .read_with(cx, |d, _| d.default_name().map(str::to_owned))
        }),
        _ => None,
    };
    let deadline = Instant::now() + SCHEMA_WAIT;
    loop {
        // Ask for every schema in scope; `Some` once they are all loaded
        // (or failed).
        let ready = meta.update(cx, |m, cx| {
            match &m.status {
                MetaStatus::Ready => {}
                MetaStatus::Loading => return None,
                MetaStatus::Disconnected | MetaStatus::Failed(_) => {
                    return Some((Arc::new(Catalog::default()), Vec::new(), Vec::new()));
                }
            }
            let catalog = m.catalog();
            let scope: Vec<String> = catalog
                .schemas
                .iter()
                .map(|s| s.name.clone())
                .filter(|s| match &only {
                    Some(o) => o == s,
                    None => !is_system_schema(s),
                })
                .collect();
            let mut pending = false;
            for s in &scope {
                let loaded = catalog.schema(s).is_some_and(|s| s.tables.is_some());
                if !loaded && m.error(s).is_none() {
                    m.ensure_schema(s, cx);
                    pending = true;
                }
            }
            (!pending).then(|| (catalog, scope, m.ai_foreign_keys()))
        });
        if let Some((catalog, scope, fks)) = ready {
            let scope: Vec<&str> = scope.iter().map(String::as_str).collect();
            return tabula_sql::build_focused_schema_context(
                &catalog,
                &scope,
                &fks,
                hints,
                MAX_CONTEXT_TABLES,
            );
        }
        if Instant::now() >= deadline {
            // Send what is loaded so far rather than nothing.
            let (catalog, fks) = meta.read_with(cx, |m, _| (m.catalog(), m.ai_foreign_keys()));
            let scope: Vec<&str> = only.as_deref().into_iter().collect();
            return tabula_sql::build_focused_schema_context(
                &catalog,
                &scope,
                &fks,
                hints,
                MAX_CONTEXT_TABLES,
            );
        }
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
    }
}

/// A sentence the user can act on, from a raw request error.
fn friendly_error(raw: &str) -> String {
    let message = raw.trim_start_matches("connection failed: ").to_owned();
    let lower = message.to_lowercase();
    if lower.contains("api error 401") || lower.contains("api error 403") {
        "The API key was rejected. Check it in Settings → AI Assistant.".into()
    } else if lower.contains("api error 429") {
        "The AI service is rate limiting requests. Wait a moment and retry.".into()
    } else if lower.contains("api error 5") || lower.contains("overloaded") {
        "The AI service is busy right now. Retry in a moment.".into()
    } else if lower.contains("cannot reach") {
        "Cannot reach the AI service. Check your network or the base URL in Settings.".into()
    } else {
        message
    }
}

impl Render for AiChat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let enabled = settings(cx).ai.enabled;
        let connected = self.ctx.is_some();
        let database = self.database_name(cx);
        let mode = self.mode(cx);
        let running = self.running.is_some();
        let key = self.key(cx);
        let conversation = key.as_ref().and_then(|k| self.conversations.get(k));
        let has_turns = conversation.is_some_and(|c| !c.turns.is_empty());
        let can_send = enabled && connected && !running;

        let muted = |text: SharedString| {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };

        // Header: what the assistant talks about.
        let context_line: SharedString = match conversation.and_then(|c| c.turns.last()) {
            Some(t) if t.tables.1 > 0 => format!(
                "{} of {} tables sent · schema only, never row data",
                t.tables.0, t.tables.1
            )
            .into(),
            _ => "Only schema metadata is sent, never row data".into(),
        };
        let header = v_flex()
            .px_3()
            .py_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child("AI ASSISTANT"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("ai-clear")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Delete)
                            .tooltip("Clear this conversation")
                            .disabled(!has_turns)
                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                    )
                    .child(
                        Button::new("ai-close")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Hide the assistant")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AiChatEvent::Close))),
                    ),
            )
            .when(connected, |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Crosshair)
                                .small()
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_semibold()
                                .child(database.clone()),
                        ),
                )
                .child(muted(context_line))
            });

        // Body: the conversation, or what to do first.
        let body: AnyElement = if !connected {
            notice("Connect to a database to ask about it.", None, &theme, cx)
        } else if !enabled {
            notice(
                "The assistant is off. Turn it on and add an API key in Settings → AI Assistant.",
                Some(
                    Button::new("ai-settings")
                        .small()
                        .label("Open Settings")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(AiChatEvent::OpenSettings))),
                ),
                &theme,
                cx,
            )
        } else if let Some(conversation) = conversation.filter(|c| !c.turns.is_empty()) {
            let turns: Vec<AnyElement> = conversation
                .turns
                .iter()
                .enumerate()
                .map(|(ix, t)| render_turn(ix, t, running, &theme, cx))
                .collect();
            div()
                .id("ai-turns")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(v_flex().p_3().gap_3().children(turns))
                .into_any_element()
        } else {
            v_flex()
                .p_3()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .child(format!("Ask anything about {database}.")),
                )
                .child(muted(
                    "The assistant reads its tables, columns and keys, answers in your \
                     language and suggests SQL you can insert or run. Follow-up questions \
                     keep the context."
                        .into(),
                ))
                .child(muted("Try: “Doanh thu theo tháng của từng khách hàng”, “Which tables reference orders?”".into()))
                .into_any_element()
        };

        // Footer: mode, input, send.
        let footer = v_flex()
            .p_2()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Select::new(&self.mode).small()),
                    )
                    .child(if running {
                        Button::new("ai-stop")
                            .small()
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    } else {
                        Button::new("ai-send")
                            .small()
                            .primary()
                            .label("Send")
                            .disabled(!can_send)
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
                    }),
            )
            .when(mode == AiMode::Fix, |el| {
                el.child(Textarea::new(&self.error).small())
            })
            .child(
                Textarea::new(&self.input)
                    .small()
                    .disabled(!enabled || !connected),
            )
            .child(muted(mode.placeholder(&database).into()));

        v_flex()
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .child(footer)
    }
}

/// A centered message with an optional action, for the empty states.
fn notice(
    text: &'static str,
    action: Option<Button>,
    theme: &gpui_kit::component::theme::Theme,
    _: &mut Context<AiChat>,
) -> AnyElement {
    v_flex()
        .p_4()
        .gap_2()
        .items_start()
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(text),
        )
        .children(action)
        .into_any_element()
}

fn render_turn(
    ix: usize,
    t: &Turn,
    busy: bool,
    theme: &gpui_kit::component::theme::Theme,
    cx: &mut Context<AiChat>,
) -> AnyElement {
    let question = v_flex()
        .self_end()
        .max_w(relative(0.9))
        .px_2()
        .py_1()
        .gap_1()
        .rounded_md()
        .bg(theme.secondary)
        .when(t.mode != AiMode::Generate, |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(t.mode.label()),
            )
        })
        .child(
            div()
                .text_sm()
                .whitespace_normal()
                .child(t.question.clone()),
        )
        .when(!t.error_text.is_empty(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(t.error_text.clone()),
            )
        });

    let answer: AnyElement = if t.answer.is_empty() && t.running {
        div()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(if t.sent.is_empty() {
                "Reading the schema…"
            } else {
                "Thinking…"
            })
            .into_any_element()
    } else {
        TextView::markdown(("ai-answer", ix), t.answer.clone())
            .selectable(true)
            .text_sm()
            .into_any_element()
    };

    let verdict = t.validation.as_ref().map(|v| {
        if !v.syntax_errors.is_empty() {
            (format!("⚠ {}", v.syntax_errors.join("; ")), theme.danger)
        } else if v.is_safe_to_preview {
            ("✓ read-only".to_string(), theme.success)
        } else {
            (
                "⚠ changes data or schema: review before running".to_string(),
                theme.warning,
            )
        }
    });

    let actions = t.sql.clone().filter(|_| !t.running).map(|sql| {
        let run_sql = sql.clone();
        h_flex()
            .gap_2()
            .flex_wrap()
            .children(verdict.map(|(text, color)| div().text_xs().text_color(color).child(text)))
            .child(div().flex_1())
            .child(
                Button::new(("ai-insert", ix))
                    .small()
                    .label("Insert")
                    .tooltip("Put the SQL in a console of this database")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.insert(sql.clone(), false, cx)),
                    ),
            )
            .child(
                Button::new(("ai-run", ix))
                    .small()
                    .label("Run")
                    .tooltip("Insert and run; the usual confirmations still apply")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.insert(run_sql.clone(), true, cx)),
                    ),
            )
    });

    let failure = t.failed.clone().map(|why| {
        h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(why),
            )
            .child(
                Button::new(("ai-retry", ix))
                    .small()
                    .label("Retry")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, window, cx| this.retry(ix, window, cx))),
            )
    });

    v_flex()
        .gap_1()
        .min_w_0()
        .child(question)
        .when(!(t.answer.is_empty() && !t.running), |el| el.child(answer))
        .children(actions)
        .children(failure)
        .when_some(t.model.clone().filter(|_| !t.running), |el, model| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(model),
            )
        })
        .into_any_element()
}
