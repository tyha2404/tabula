//! AI Assistant tool tab: ask for SQL in natural language, explain a query,
//! fix an error, optimize, convert dialects. Answers stream in; generated
//! SQL is shown as a suggestion with its safety check, and only goes to a
//! console when the user clicks Insert or Run.

use std::sync::Arc;

use futures::channel::mpsc;
use futures::{FutureExt as _, StreamExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_ai::{AiConfig, AiContext, AiError, AiProvider, Answer, Task as AiTask};
use tabula_config::{AiProviderChoice, KeyringSecrets, SecretStore};
use tabula_core::{Environment, Error};
use tabula_sql::Dialect;

use crate::connection_manager::Choice;
use crate::settings::settings;
use crate::tools::{ToolContext, ToolEvent};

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
            AiMode::Generate => "Question → SQL",
            AiMode::Explain => "Explain query",
            AiMode::Fix => "Fix an error",
            AiMode::Optimize => "Optimize query",
            AiMode::ReviewSafety => "Review Prod safety",
            AiMode::ToPostgres => "Convert to PostgreSQL",
            AiMode::ToMySql => "Convert to MySQL",
            AiMode::ToSqlite => "Convert to SQLite",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            AiMode::Generate => "e.g. Tổng doanh thu theo tháng năm 2026 của từng khách hàng",
            AiMode::Fix => "Paste the query; the error goes in the box below",
            _ => "Paste the SQL (or open the assistant from a console with it selected)",
        }
    }
}

enum State {
    Idle,
    Running,
    Done(Answer),
    Failed(String),
}

pub struct AiPanel {
    ctx: ToolContext,
    mode: Entity<SelectState<Vec<Choice<AiMode>>>>,
    input: Entity<EditorState>,
    error: Entity<EditorState>,
    output: Entity<EditorState>,
    suggestion: Entity<EditorState>,
    streamed: String,
    state: State,
    _task: Option<Task<()>>,
}

impl EventEmitter<ToolEvent> for AiPanel {}

impl AiPanel {
    pub fn new(
        ctx: ToolContext,
        mode: AiMode,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode_state = cx.new(|cx| {
            let items = AiMode::ALL
                .iter()
                .map(|m| Choice::new(*m, m.label()))
                .collect();
            let ix = AiMode::ALL.iter().position(|m| *m == mode).unwrap_or(0);
            SelectState::new(items, Some(IndexPath::new(ix)), window, cx)
        });
        let editor = |lang: Option<&'static str>,
                      text: String,
                      window: &mut Window,
                      cx: &mut Context<Self>| {
            cx.new(|cx| {
                let e = EditorState::new(window, cx)
                    .line_number(false)
                    .soft_wrap(true)
                    .default_value(text);
                match lang {
                    Some(l) => e.language(l),
                    None => e,
                }
            })
        };
        let input = editor(Some("sql"), text, window, cx);
        let error = editor(None, String::new(), window, cx);
        let output = editor(None, String::new(), window, cx);
        let suggestion = editor(Some("sql"), String::new(), window, cx);
        Self {
            ctx,
            mode: mode_state,
            input,
            error,
            output,
            suggestion,
            streamed: String::new(),
            state: State::Idle,
            _task: None,
        }
    }

    fn mode(&self, cx: &App) -> AiMode {
        self.mode
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(AiMode::Generate)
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

    fn context(&self, cx: &App) -> AiContext {
        let schema = if settings(cx).ai.send_schema {
            let meta = self.ctx.databases.read(cx).default_metadata();
            let catalog = meta.read(cx).catalog();
            tabula_sql::build_schema_context(&catalog, 80)
        } else {
            String::new()
        };
        AiContext {
            dialect: self.ctx.dialect(),
            schema,
            production: self.ctx.source.environment == Environment::Production,
        }
    }

    fn task(&self, cx: &App) -> Option<AiTask> {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return None;
        }
        Some(match self.mode(cx) {
            AiMode::Generate => AiTask::GenerateSql { question: text },
            AiMode::Explain => AiTask::Explain { sql: text },
            AiMode::Fix => AiTask::FixError {
                sql: text,
                error: self.error.read(cx).value().trim().to_string(),
            },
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
        })
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.state, State::Running) {
            return;
        }
        let Some(task) = self.task(cx) else {
            self.state = State::Failed("Type a question or paste a query first.".into());
            cx.notify();
            return;
        };
        let mut config = self.config(cx);
        let ctx = self.context(cx);
        // Settings are checked before the key is even read.
        if let Err(e) = tabula_ai::check_allowed(
            &AiConfig {
                api_key: Some("-".into()),
                ..config.clone()
            },
            &ctx,
        ) {
            self.state = State::Failed(e.to_string());
            cx.notify();
            return;
        }
        self.streamed.clear();
        self.output.update(cx, |e, cx| e.set_value("", window, cx));
        self.suggestion
            .update(cx, |e, cx| e.set_value("", window, cx));
        self.state = State::Running;
        cx.notify();

        let provider = config.provider;
        let (tx, mut rx) = mpsc::unbounded::<String>();
        let request = crate::runtime::run(async move {
            config.api_key = tokio::task::spawn_blocking(move || stored_key(provider))
                .await
                .map_err(|e| Error::Connect(e.to_string()))?;
            let task = Arc::new(task);
            tabula_ai::ask(&config, &ctx, &task, |text| {
                tx.unbounded_send(text.to_owned()).ok();
            })
            .await
            .map_err(|e: AiError| Error::Connect(e.to_string()))
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let mut request = std::pin::pin!(request.fuse());
            let result = loop {
                futures::select_biased! {
                    text = rx.next() => if let Some(text) = text {
                        this.update_in(cx, |this, window, cx| this.append(&text, window, cx)).ok();
                    },
                    result = request.as_mut() => break result,
                }
            };
            // Text that arrived just before the end.
            while let Ok(text) = rx.try_recv() {
                this.update_in(cx, |this, window, cx| this.append(&text, window, cx))
                    .ok();
            }
            this.update_in(cx, |this, window, cx| this.finish(result, window, cx))
                .ok();
        }));
    }

    fn append(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.streamed.push_str(text);
        let all = self.streamed.clone();
        self.output.update(cx, |e, cx| e.set_value(all, window, cx));
        cx.notify();
    }

    fn finish(
        &mut self,
        result: Result<Answer, Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state = match result {
            Ok(answer) => {
                let text = answer.text.clone();
                self.output
                    .update(cx, |e, cx| e.set_value(text, window, cx));
                if let Some(sql) = answer.sql.clone() {
                    self.suggestion
                        .update(cx, |e, cx| e.set_value(sql, window, cx));
                }
                State::Done(answer)
            }
            Err(e) => State::Failed(
                e.to_string()
                    .trim_start_matches("connection failed: ")
                    .to_owned(),
            ),
        };
        self._task = None;
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self._task = None;
        self.state = State::Idle;
        cx.notify();
    }

    fn send_to_console(&mut self, run: bool, cx: &mut Context<Self>) {
        let sql = self.suggestion.read(cx).value().trim().to_string();
        if !sql.is_empty() {
            cx.emit(ToolEvent::OpenInConsole {
                title: None,
                sql,
                run,
            });
        }
    }
}

impl Render for AiPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mode = self.mode(cx);
        let running = matches!(self.state, State::Running);
        let enabled = settings(cx).ai.enabled;
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let (status, color): (SharedString, Hsla) = match &self.state {
            State::Idle if !enabled => (
                "The assistant is off — turn it on in Settings → AI Assistant.".into(),
                theme.warning,
            ),
            State::Idle => (
                format!(
                    "{} · only schema metadata is sent, never row data",
                    settings(cx).ai.model
                )
                .into(),
                theme.muted_foreground,
            ),
            State::Running => ("Thinking…".into(), theme.muted_foreground),
            State::Done(a) => (
                format!("Answered by {}", a.model.as_deref().unwrap_or("Claude")).into(),
                theme.muted_foreground,
            ),
            State::Failed(e) => (e.clone().into(), theme.danger),
        };
        let verdict = match &self.state {
            State::Done(Answer {
                validation: Some(v),
                ..
            }) => Some(if !v.syntax_errors.is_empty() {
                (
                    format!("⚠ {}", v.syntax_errors.join("; ")),
                    theme.danger,
                    false,
                )
            } else if v.is_safe_to_preview {
                ("✓ read-only".to_string(), theme.success, true)
            } else {
                (
                    "⚠ changes data or schema — review before running".to_string(),
                    theme.warning,
                    false,
                )
            }),
            _ => None,
        };
        let has_sql = matches!(&self.state, State::Done(a) if a.sql.is_some());
        let safe = verdict.as_ref().is_some_and(|v| v.2);

        v_flex()
            .size_full()
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(220.)).child(Select::new(&self.mode).small()))
                    .child(div().flex_1())
                    .child(
                        Button::new("ai-stop")
                            .small()
                            .ghost()
                            .label("Stop")
                            .disabled(!running)
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                    )
                    .child(
                        Button::new("ai-send")
                            .small()
                            .primary()
                            .label("Ask")
                            .disabled(running)
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
            .child(label(mode.placeholder()))
            .child(
                div()
                    .h(px(110.))
                    .border_1()
                    .border_color(theme.border)
                    .rounded_md()
                    .child(Editor::new(&self.input).bordered(false).h_full()),
            )
            .when(mode == AiMode::Fix, |el| {
                el.child(label("Error message")).child(
                    div()
                        .h(px(60.))
                        .border_1()
                        .border_color(theme.border)
                        .rounded_md()
                        .child(Editor::new(&self.error).bordered(false).h_full()),
                )
            })
            .child(div().text_xs().text_color(color).child(status))
            .child(label("ANSWER"))
            .child(
                div()
                    .flex_1()
                    .min_h(px(80.))
                    .border_1()
                    .border_color(theme.border)
                    .rounded_md()
                    .child(
                        Editor::new(&self.output)
                            .bordered(false)
                            .readonly(true)
                            .h_full(),
                    ),
            )
            .when(has_sql, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .child(label("SUGGESTED SQL (editable)"))
                        .children(
                            verdict.map(|(text, color, _)| {
                                div().text_xs().text_color(color).child(text)
                            }),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("ai-insert")
                                .small()
                                .label("Insert into console")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.send_to_console(false, cx)),
                                ),
                        )
                        .child(
                            Button::new("ai-run")
                                .small()
                                .label("Run in console")
                                .tooltip(if safe {
                                    "Insert and run"
                                } else {
                                    "Insert and run — the usual confirmation still applies"
                                })
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.send_to_console(true, cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .h(px(120.))
                        .border_1()
                        .border_color(theme.border)
                        .rounded_md()
                        .child(Editor::new(&self.suggestion).bordered(false).h_full()),
                )
            })
    }
}
