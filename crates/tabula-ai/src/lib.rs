//! AI assistant: a small streaming client for the Claude Messages API and
//! the prompts Tabula sends (question → SQL, explain, fix an error,
//! optimize with a plan, convert between dialects).
//!
//! Privacy rules live here so they cannot be bypassed by the UI:
//! - nothing is sent while [`AiConfig::enabled`] is false (no request is
//!   even built);
//! - only schema metadata goes out: table and column names/types from the
//!   catalog, never row data;
//! - the caller decides whether a Production connection may be used
//!   ([`AiConfig::allow_production`]).
//!
//! Generated SQL is never executed here: it comes back as an [`Answer`]
//! with the validation of `tabula_sql::validate_generated_sql`, and the UI
//! shows it as a suggestion to insert or run.

use std::fmt;

use futures::StreamExt as _;
use serde_json::{Value as Json, json};
use tabula_sql::{AiSqlValidation, Dialect};

/// Model used unless the user picks another in Settings.
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Faster, cheaper model offered in Settings.
pub const FAST_MODEL: &str = "claude-haiku-5-5";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const GOOGLE_DEFAULT_MODEL: &str = "gemini-2.5-flash";
pub const GOOGLE_DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-4o";
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com";
pub const LOCAL_DEFAULT_MODEL: &str = "qwen2.5-coder:7b";
pub const LOCAL_DEFAULT_BASE_URL: &str = "http://localhost:11434";
const API_VERSION: &str = "2026-10-21";
/// Re-run a declined request on a fallback model chosen by the server.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_TOKENS: u32 = 16_000;

/// Supported LLM API providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiProvider {
    #[default]
    Anthropic,
    Google,
    OpenAi,
    Local,
}

impl AiProvider {
    pub const ALL: [AiProvider; 4] = [
        AiProvider::Anthropic,
        AiProvider::Google,
        AiProvider::OpenAi,
        AiProvider::Local,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "Claude (Anthropic)",
            AiProvider::Google => "Gemini (Google AI Studio)",
            AiProvider::OpenAi => "OpenAI / Compatible",
            AiProvider::Local => "Local LLM (Ollama / LM Studio)",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            AiProvider::Anthropic => DEFAULT_MODEL,
            AiProvider::Google => GOOGLE_DEFAULT_MODEL,
            AiProvider::OpenAi => OPENAI_DEFAULT_MODEL,
            AiProvider::Local => LOCAL_DEFAULT_MODEL,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            AiProvider::Anthropic => DEFAULT_BASE_URL,
            AiProvider::Google => GOOGLE_DEFAULT_BASE_URL,
            AiProvider::OpenAi => OPENAI_DEFAULT_BASE_URL,
            AiProvider::Local => LOCAL_DEFAULT_BASE_URL,
        }
    }

    pub fn keychain_id(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "ai:anthropic",
            AiProvider::Google => "ai:google",
            AiProvider::OpenAi => "ai:openai",
            AiProvider::Local => "ai:local",
        }
    }

    pub fn env_vars(self) -> &'static [&'static str] {
        match self {
            AiProvider::Anthropic => &["ANTHROPIC_API_KEY"],
            AiProvider::Google => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            AiProvider::OpenAi => &["OPENAI_API_KEY"],
            AiProvider::Local => &["TABULA_LOCAL_AI_KEY", "OPENAI_API_KEY"],
        }
    }

    pub fn key_placeholder(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "sk-ant-…  (stored in the system keychain)",
            AiProvider::Google => "AIza…  (stored in the system keychain)",
            AiProvider::OpenAi => "sk-…  (stored in the system keychain)",
            AiProvider::Local => "Optional (not required for Ollama / LM Studio)",
        }
    }

    /// Whether this provider requires an API key before sending a request.
    pub fn requires_api_key(self) -> bool {
        !matches!(self, AiProvider::Local)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AiConfig {
    pub enabled: bool,
    pub provider: AiProvider,
    pub api_key: Option<String>,
    pub model: String,
    /// `low` | `medium` | `high` — thinking depth and token spend (Anthropic).
    pub effort: String,
    pub base_url: String,
    /// Allow requests from connections marked Production.
    pub allow_production: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: AiProvider::Anthropic,
            api_key: None,
            model: DEFAULT_MODEL.into(),
            effort: "medium".into(),
            base_url: DEFAULT_BASE_URL.into(),
            allow_production: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    /// The assistant is turned off in Settings.
    Disabled,
    MissingKey,
    /// The connection is Production and the user did not allow it.
    ProductionBlocked,
    Http {
        status: u16,
        message: String,
    },
    Network(String),
    /// The model declined the request.
    Refused(String),
    Protocol(String),
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AiError::Disabled => write!(f, "the AI assistant is turned off in Settings"),
            AiError::MissingKey => write!(f, "no API key — add one in Settings → AI"),
            AiError::ProductionBlocked => write!(
                f,
                "this is a Production connection; allow AI for Production in Settings → AI"
            ),
            AiError::Http { status, message } => write!(f, "AI API error {status}: {message}"),
            AiError::Network(e) => write!(f, "cannot reach the AI API: {e}"),
            AiError::Refused(why) => write!(f, "the model declined the request{why}"),
            AiError::Protocol(e) => write!(f, "unexpected reply from the AI API: {e}"),
        }
    }
}

impl std::error::Error for AiError {}

/// What the user asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Task {
    /// Natural language (any language, e.g. Vietnamese) → one SQL query.
    GenerateSql {
        question: String,
    },
    Explain {
        sql: String,
    },
    /// The server rejected `sql` with `error`.
    FixError {
        sql: String,
        error: String,
    },
    /// Suggest a faster query or indexes, from the plan if there is one.
    Optimize {
        sql: String,
        plan: Option<String>,
    },
    ConvertDialect {
        sql: String,
        to: Dialect,
    },
    /// Review a SQL statement for Production safety, locks, and data loss risks.
    ReviewSafety {
        sql: String,
    },
}

impl Task {
    /// Whether the answer is expected to contain SQL to insert.
    pub fn expects_sql(&self) -> bool {
        !matches!(self, Task::Explain { .. })
    }
}

/// Where the question is asked.
#[derive(Debug, Clone, PartialEq)]
pub struct AiContext {
    pub dialect: Dialect,
    /// The database the conversation is about, if known.
    pub database: Option<String>,
    /// Schema description from `tabula_sql::build_focused_schema_context`.
    pub schema: String,
    pub production: bool,
}

/// One earlier turn of a conversation: the user message as it was sent
/// (see [`Prompt::user`]) and the assistant's full answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Exchange {
    pub user: String,
    pub assistant: String,
}

/// Earlier turns kept in a request; older ones are dropped.
pub const MAX_HISTORY: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub system: String,
    /// Earlier turns of the conversation, oldest first.
    pub history: Vec<Exchange>,
    pub user: String,
}

fn dialect_name(d: Dialect) -> &'static str {
    match d {
        Dialect::Postgres => "PostgreSQL",
        Dialect::MySql => "MySQL",
        Dialect::Sqlite => "SQLite",
        Dialect::Generic => "standard SQL",
    }
}

/// Build the prompt for `task`, after the earlier turns in `history`
/// (only the last [`MAX_HISTORY`] are kept).
pub fn build_prompt(task: &Task, ctx: &AiContext, history: &[Exchange]) -> Prompt {
    let dialect = dialect_name(ctx.dialect);
    let database = match &ctx.database {
        Some(name) => format!(" named `{name}`"),
        None => String::new(),
    };
    let mut system = format!(
        "You are the SQL assistant of Tabula, a database IDE. The user works with a \
         {dialect} database{database}. Answer in the language the user writes in. When you \
         give SQL, put exactly one statement in a single ```sql fenced block, valid for \
         {dialect}, using only tables and columns from the schema below; say so if the \
         schema cannot answer the question instead of inventing names. Prefer read-only \
         queries unless the user asks for a change. Follow-up messages refine the earlier \
         ones in this conversation. Keep explanations short."
    );
    if ctx.schema.trim().is_empty() {
        system.push_str("\n\nNo schema information is available.");
    } else {
        system.push_str("\n\nSchema (metadata only):\n");
        system.push_str(&ctx.schema);
    }
    let user = match task {
        Task::GenerateSql { question } => format!("Write a query for: {question}"),
        Task::Explain { sql } => {
            format!("Explain what this query does, step by step:\n```sql\n{sql}\n```")
        }
        Task::FixError { sql, error } => format!(
            "This query fails with the error below. Explain the cause briefly and give the \
             corrected query.\n```sql\n{sql}\n```\nError: {error}"
        ),
        Task::Optimize { sql, plan } => {
            let mut s = format!(
                "Suggest how to make this query faster (rewrite and/or indexes; give the \
                 improved query in the sql block, index DDL in prose).\n```sql\n{sql}\n```"
            );
            if let Some(plan) = plan {
                s.push_str("\nExecution plan:\n");
                s.push_str(plan);
            }
            s
        }
        Task::ConvertDialect { sql, to } => format!(
            "Convert this {dialect} query to {}. Give only the converted query and notes \
             about behaviour that differs.\n```sql\n{sql}\n```",
            dialect_name(*to)
        ),
        Task::ReviewSafety { sql } => format!(
            "Review this {dialect} statement for Production safety: check for missing WHERE \
             clauses, full table locks, long-running DDL, cascading deletes, or data loss \
             risks. List concrete risks briefly, and if unsafe, provide a safer rewrite or \
             batched migration in the ```sql block.\n```sql\n{sql}\n```"
        ),
    };
    // Small local models drift to English when only the system prompt names
    // the language: repeat it next to the question.
    let written = match task {
        Task::GenerateSql { question } => Some(question.as_str()),
        _ => history.last().map(|e| e.user.as_str()),
    };
    let mut user = user;
    if let Some(language) = written.and_then(reply_language) {
        user.push_str("\n\n");
        user.push_str(language);
    }
    let skip = history.len().saturating_sub(MAX_HISTORY);
    Prompt {
        system,
        history: history[skip..].to_vec(),
        user,
    }
}

/// A reminder of the reply language when `text` is not plain English.
fn reply_language(text: &str) -> Option<&'static str> {
    let vietnamese = text
        .chars()
        .any(|c| "ăâđêôơưĂÂĐÊÔƠƯ".contains(c) || ('\u{1EA0}'..='\u{1EF9}').contains(&c));
    if vietnamese {
        Some("Trả lời bằng tiếng Việt (Reply in Vietnamese).")
    } else if text.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        Some("Reply in the same language as this question.")
    } else {
        None
    }
}

/// JSON body of the request for the configured provider.
pub fn request_body(cfg: &AiConfig, prompt: &Prompt) -> Json {
    let model = if cfg.model.trim().is_empty() {
        cfg.provider.default_model()
    } else {
        cfg.model.trim()
    };
    // (role, text) of every turn, the new question last.
    let turns: Vec<(&str, &str)> = prompt
        .history
        .iter()
        .flat_map(|e| {
            [
                ("user", e.user.as_str()),
                ("assistant", e.assistant.as_str()),
            ]
        })
        .chain([("user", prompt.user.as_str())])
        .collect();
    let chat = |turns: &[(&str, &str)]| -> Vec<Json> {
        turns
            .iter()
            .map(|(role, text)| json!({ "role": role, "content": text }))
            .collect()
    };
    match cfg.provider {
        AiProvider::Anthropic => json!({
            "model": model,
            "max_tokens": MAX_TOKENS,
            "stream": true,
            "system": prompt.system,
            "messages": chat(&turns),
            "thinking": { "type": "adaptive" },
            "output_config": { "effort": cfg.effort },
            "fallbacks": "default",
        }),
        AiProvider::Google => {
            let contents: Vec<Json> = turns
                .iter()
                .map(|(role, text)| {
                    let role = if *role == "assistant" {
                        "model"
                    } else {
                        "user"
                    };
                    json!({ "role": role, "parts": [{ "text": text }] })
                })
                .collect();
            json!({
                "system_instruction": { "parts": [{ "text": prompt.system }] },
                "contents": contents,
                "generationConfig": { "maxOutputTokens": MAX_TOKENS },
            })
        }
        AiProvider::OpenAi | AiProvider::Local => {
            let mut messages = vec![json!({ "role": "system", "content": prompt.system })];
            messages.extend(chat(&turns));
            json!({
                "model": model,
                "stream": true,
                "messages": messages,
            })
        }
    }
}

/// The final answer.
#[derive(Debug, Clone)]
pub struct Answer {
    pub text: String,
    /// The SQL of the first ```sql block, if any.
    pub sql: Option<String>,
    pub validation: Option<AiSqlValidation>,
    /// Model that produced the answer (a fallback may have served it).
    pub model: Option<String>,
    pub stop_reason: Option<String>,
}

/// Check the request may be sent at all. Called before anything else so a
/// disabled assistant never touches the network.
pub fn check_allowed(cfg: &AiConfig, ctx: &AiContext) -> Result<String, AiError> {
    if !cfg.enabled {
        return Err(AiError::Disabled);
    }
    if ctx.production && !cfg.allow_production {
        return Err(AiError::ProductionBlocked);
    }
    match cfg.api_key.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => Ok(key.to_owned()),
        _ if !cfg.provider.requires_api_key() => Ok(String::new()),
        _ => Err(AiError::MissingKey),
    }
}

/// Run `task`, calling `on_text` with each piece of text as it streams.
/// Needs a Tokio runtime.
pub async fn ask(
    cfg: &AiConfig,
    ctx: &AiContext,
    task: &Task,
    on_text: impl FnMut(&str),
) -> Result<Answer, AiError> {
    ask_with_history(cfg, ctx, &[], task, on_text).await
}

/// [`ask`] as a follow-up to the earlier turns in `history`.
pub async fn ask_with_history(
    cfg: &AiConfig,
    ctx: &AiContext,
    history: &[Exchange],
    task: &Task,
    mut on_text: impl FnMut(&str),
) -> Result<Answer, AiError> {
    let key = check_allowed(cfg, ctx)?;
    let prompt = build_prompt(task, ctx, history);
    let base = if cfg.base_url.trim().is_empty() {
        cfg.provider.default_base_url()
    } else {
        cfg.base_url.trim()
    }
    .trim_end_matches('/');
    let model = if cfg.model.trim().is_empty() {
        cfg.provider.default_model()
    } else {
        cfg.model.trim()
    };

    // reqwest is built without its own provider: use ring, like the drivers.
    // Fails harmlessly when a provider is already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let req = match cfg.provider {
        AiProvider::Anthropic => client
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION)
            .header("anthropic-beta", FALLBACK_BETA),
        AiProvider::Google => client
            .post(format!(
                "{base}/v1beta/models/{model}:streamGenerateContent?alt=sse"
            ))
            .header("x-goog-api-key", key),
        AiProvider::OpenAi => client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(key),
        AiProvider::Local => {
            let r = client.post(format!("{base}/v1/chat/completions"));
            if key.is_empty() {
                r
            } else {
                r.bearer_auth(key)
            }
        }
    };
    let response = req
        .header("content-type", "application/json")
        .json(&request_body(cfg, &prompt))
        .send()
        .await
        .map_err(|e| AiError::Network(e.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(AiError::Http {
            status: status.as_u16(),
            message: error_message(&body),
        });
    }
    let mut parser = SseParser::default();
    let mut state = StreamState::default();
    let mut bytes = response.bytes_stream();
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| AiError::Network(e.to_string()))?;
        for event in parser.push(&chunk) {
            if let Some(text) = state.apply(cfg.provider, &event)? {
                on_text(&text);
            }
        }
    }
    state.finish(ctx.dialect, task.expects_sql())
}

/// `error.message` of an API error body, or the body itself.
fn error_message(body: &str) -> String {
    serde_json::from_str::<Json>(body)
        .ok()
        .and_then(|j| j["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

/// One server-sent event: its `data:` payload parsed as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: Json,
}

/// Splits an SSE byte stream into events; chunks may cut anywhere,
/// including inside a UTF-8 character.
#[derive(Default)]
pub struct SseParser {
    pending: Vec<u8>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(end) = find_event_end(&self.pending) {
            let raw: Vec<u8> = self.pending.drain(..end.0 + end.1).collect();
            let text = String::from_utf8_lossy(&raw[..end.0]);
            let mut event = None;
            let mut data = String::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    event = Some(v.trim().to_owned());
                } else if let Some(v) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(v.strip_prefix(' ').unwrap_or(v));
                }
            }
            if let Ok(data) = serde_json::from_str(&data) {
                out.push(SseEvent { event, data });
            }
        }
        out
    }
}

/// End of the first event (`\n\n` or `\r\n\r\n`): (content length, separator length).
fn find_event_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Accumulates the streamed message.
#[derive(Default)]
pub struct StreamState {
    text: String,
    model: Option<String>,
    stop_reason: Option<String>,
    refusal: Option<String>,
}

impl StreamState {
    /// Apply one event; returns new visible text.
    pub fn apply(
        &mut self,
        provider: AiProvider,
        event: &SseEvent,
    ) -> Result<Option<String>, AiError> {
        let data = &event.data;
        if data["error"].is_object() {
            return Err(AiError::Http {
                status: data["error"]["code"].as_u64().unwrap_or(0) as u16,
                message: data["error"]["message"]
                    .as_str()
                    .unwrap_or("stream error")
                    .to_owned(),
            });
        }
        match provider {
            AiProvider::Anthropic => self.apply_anthropic(data),
            AiProvider::Google => self.apply_google(data),
            AiProvider::OpenAi | AiProvider::Local => self.apply_openai(data),
        }
    }

    fn apply_anthropic(&mut self, data: &Json) -> Result<Option<String>, AiError> {
        match data["type"].as_str().unwrap_or_default() {
            "message_start" => {
                self.model = data["message"]["model"].as_str().map(str::to_owned);
            }
            "content_block_delta" if data["delta"]["type"] == "text_delta" => {
                let text = data["delta"]["text"].as_str().unwrap_or_default();
                self.text.push_str(text);
                return Ok(Some(text.to_owned()));
            }
            "message_delta" => {
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(explanation) = data["delta"]["stop_details"]["explanation"].as_str() {
                    self.refusal = Some(explanation.to_owned());
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn apply_google(&mut self, data: &Json) -> Result<Option<String>, AiError> {
        if let Some(model) = data["modelVersion"].as_str() {
            self.model = Some(model.to_owned());
        }
        if let Some(reason) = data["candidates"][0]["finishReason"].as_str() {
            let mapped = match reason {
                "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => {
                    self.refusal = Some(reason.to_owned());
                    "refusal"
                }
                other => other,
            };
            self.stop_reason = Some(mapped.to_owned());
        }
        if let Some(parts) = data["candidates"][0]["content"]["parts"].as_array() {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part["text"].as_str() {
                    out.push_str(text);
                }
            }
            if !out.is_empty() {
                self.text.push_str(&out);
                return Ok(Some(out));
            }
        }
        Ok(None)
    }

    fn apply_openai(&mut self, data: &Json) -> Result<Option<String>, AiError> {
        if let Some(model) = data["model"].as_str() {
            self.model = Some(model.to_owned());
        }
        if let Some(reason) = data["choices"][0]["finish_reason"].as_str() {
            let mapped = if reason == "content_filter" {
                self.refusal = Some("content_filter".into());
                "refusal"
            } else {
                reason
            };
            self.stop_reason = Some(mapped.to_owned());
        }
        if let Some(text) = data["choices"][0]["delta"]["content"].as_str()
            && !text.is_empty()
        {
            self.text.push_str(text);
            return Ok(Some(text.to_owned()));
        }
        Ok(None)
    }

    pub fn finish(self, dialect: Dialect, expects_sql: bool) -> Result<Answer, AiError> {
        if self.stop_reason.as_deref() == Some("refusal") {
            let why = self.refusal.map(|r| format!(": {r}")).unwrap_or_default();
            return Err(AiError::Refused(why));
        }
        if self.stop_reason.is_none() && self.text.is_empty() {
            return Err(AiError::Protocol(
                "the stream ended without a message".into(),
            ));
        }
        let sql = expects_sql.then(|| extract_sql(&self.text)).flatten();
        let validation = sql
            .as_deref()
            .map(|s| tabula_sql::validate_generated_sql(s, dialect));
        Ok(Answer {
            text: self.text,
            sql,
            validation,
            model: self.model,
            stop_reason: self.stop_reason,
        })
    }
}

/// Content of the first ```sql fenced block (or the first unlabeled one).
pub fn extract_sql(text: &str) -> Option<String> {
    let mut rest = text;
    let mut fallback = None;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let (lang, body) = after.split_once('\n')?;
        let end = body.find("```").unwrap_or(body.len());
        let code = body[..end].trim();
        let lang = lang.trim().to_ascii_lowercase();
        if lang == "sql" && !code.is_empty() {
            return Some(code.to_owned());
        }
        if lang.is_empty() && fallback.is_none() && !code.is_empty() {
            fallback = Some(code.to_owned());
        }
        rest = body.get(end + 3..).unwrap_or("");
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> AiContext {
        AiContext {
            dialect: Dialect::Postgres,
            database: Some("shop".into()),
            schema: "users(id int, name text)".into(),
            production: false,
        }
    }

    fn enabled() -> AiConfig {
        AiConfig {
            enabled: true,
            api_key: Some("sk-test".into()),
            ..AiConfig::default()
        }
    }

    #[test]
    fn disabled_assistant_never_sends() {
        let cfg = AiConfig {
            api_key: Some("sk".into()),
            // Unroutable: a request would fail with Network, not Disabled.
            base_url: "http://127.0.0.1:9".into(),
            ..AiConfig::default()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let task = Task::Explain {
            sql: "SELECT 1".into(),
        };
        let result = rt.block_on(ask(&cfg, &ctx(), &task, |_| panic!("no text expected")));
        assert_eq!(result.unwrap_err(), AiError::Disabled);
    }

    #[test]
    fn production_and_key_checks() {
        let mut c = ctx();
        c.production = true;
        assert_eq!(
            check_allowed(&enabled(), &c),
            Err(AiError::ProductionBlocked)
        );
        let allowed = AiConfig {
            allow_production: true,
            ..enabled()
        };
        assert!(check_allowed(&allowed, &c).is_ok());
        let no_key = AiConfig {
            api_key: Some("  ".into()),
            ..enabled()
        };
        assert_eq!(check_allowed(&no_key, &ctx()), Err(AiError::MissingKey));
    }

    #[test]
    fn prompt_carries_schema_and_dialect() {
        let p = build_prompt(
            &Task::GenerateSql {
                question: "tổng doanh thu theo tháng".into(),
            },
            &ctx(),
            &[],
        );
        assert!(p.system.contains("PostgreSQL"));
        assert!(p.system.contains("named `shop`"));
        assert!(p.system.contains("users(id int, name text)"));
        assert!(p.user.contains("tổng doanh thu theo tháng"));
        let body = request_body(&enabled(), &p);
        assert_eq!(body["model"], DEFAULT_MODEL);
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn the_reply_language_is_repeated_next_to_the_question() {
        let ask = |q: &str| {
            let task = Task::GenerateSql { question: q.into() };
            build_prompt(&task, &ctx(), &[]).user
        };
        assert!(ask("Tổng tiền theo khách hàng").contains("tiếng Việt"));
        assert!(ask("顧客ごとの売上").contains("same language"));
        assert!(!ask("total per customer").contains("Reply in"));
        // A follow-up SQL task keeps the language of the conversation.
        let history = [Exchange {
            user: "Đếm đơn hàng".into(),
            assistant: "…".into(),
        }];
        let task = Task::Explain {
            sql: "SELECT 1".into(),
        };
        assert!(
            build_prompt(&task, &ctx(), &history)
                .user
                .contains("tiếng Việt")
        );
    }

    #[test]
    fn follow_ups_carry_the_conversation() {
        let history: Vec<Exchange> = (0..MAX_HISTORY + 2)
            .map(|i| Exchange {
                user: format!("q{i}"),
                assistant: format!("a{i}"),
            })
            .collect();
        let task = Task::GenerateSql {
            question: "only VIP customers".into(),
        };
        let p = build_prompt(&task, &ctx(), &history);
        assert_eq!(p.history.len(), MAX_HISTORY);
        assert_eq!(p.history[0].user, "q2", "the oldest turns are dropped");

        let body = request_body(&enabled(), &p);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), MAX_HISTORY * 2 + 1);
        assert_eq!(messages[0]["content"], "q2");
        assert_eq!(messages[1]["role"], "assistant");
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("VIP")
        );

        let google = AiConfig {
            provider: AiProvider::Google,
            ..enabled()
        };
        let body = request_body(&google, &p);
        assert_eq!(body["contents"][1]["role"], "model");

        let openai = AiConfig {
            provider: AiProvider::OpenAi,
            ..enabled()
        };
        let body = request_body(&openai, &p);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["role"], "assistant");
    }

    #[test]
    fn parses_stream_split_anywhere() {
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Đây: ```sql\\nSELECT \"}}\n\n",
            "event: content_block_delta\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"id FROM users\\n```\"}}\r\n\r\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
        .as_bytes();
        // Feed it in 3-byte pieces, cutting through UTF-8 characters.
        let mut parser = SseParser::default();
        let mut state = StreamState::default();
        let mut seen = String::new();
        for piece in stream.chunks(3) {
            for e in parser.push(piece) {
                if let Some(t) = state.apply(AiProvider::Anthropic, &e).unwrap() {
                    seen.push_str(&t);
                }
            }
        }
        assert!(seen.starts_with("Đây: "));
        let answer = state.finish(Dialect::Postgres, true).unwrap();
        assert_eq!(answer.sql.as_deref(), Some("SELECT id FROM users"));
        assert_eq!(answer.model.as_deref(), Some("claude-opus-5-5"));
        assert!(answer.validation.unwrap().is_safe_to_preview);
    }

    #[test]
    fn refusal_and_stream_error() {
        let mut state = StreamState::default();
        let e = SseEvent {
            event: None,
            data: json!({"type":"message_delta","delta":{"stop_reason":"refusal"}}),
        };
        state.apply(AiProvider::Anthropic, &e).unwrap();
        assert!(matches!(
            state.finish(Dialect::Postgres, true),
            Err(AiError::Refused(_))
        ));
        let mut state = StreamState::default();
        let e = SseEvent {
            event: None,
            data: json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        };
        assert!(matches!(
            state.apply(AiProvider::Anthropic, &e),
            Err(AiError::Http { .. })
        ));
    }

    #[test]
    fn google_gemini_request_and_stream() {
        let cfg = AiConfig {
            provider: AiProvider::Google,
            model: AiProvider::Google.default_model().into(),
            base_url: AiProvider::Google.default_base_url().into(),
            ..enabled()
        };
        let p = build_prompt(
            &Task::GenerateSql {
                question: "count users".into(),
            },
            &ctx(),
            &[],
        );
        let body = request_body(&cfg, &p);
        assert!(
            body["system_instruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("PostgreSQL")
        );
        assert_eq!(body["contents"][0]["role"], "user");

        let stream = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"```sql\\nSELECT COUNT(*) \"}],\"role\":\"model\"}}],\"modelVersion\":\"gemini-2.5-flash\"}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"FROM users;\\n```\"}],\"role\":\"model\"},\"finishReason\":\"STOP\"}],\"modelVersion\":\"gemini-2.5-flash\"}\n\n",
        )
        .as_bytes();
        let mut parser = SseParser::default();
        let mut state = StreamState::default();
        for e in parser.push(stream) {
            state.apply(AiProvider::Google, &e).unwrap();
        }
        let answer = state.finish(Dialect::Postgres, true).unwrap();
        assert_eq!(answer.sql.as_deref(), Some("SELECT COUNT(*) FROM users;"));
        assert_eq!(answer.model.as_deref(), Some("gemini-2.5-flash"));
    }

    #[test]
    fn openai_request_and_stream() {
        let cfg = AiConfig {
            provider: AiProvider::OpenAi,
            model: AiProvider::OpenAi.default_model().into(),
            base_url: AiProvider::OpenAi.default_base_url().into(),
            ..enabled()
        };
        let p = build_prompt(
            &Task::GenerateSql {
                question: "list users".into(),
            },
            &ctx(),
            &[],
        );
        let body = request_body(&cfg, &p);
        assert_eq!(body["model"], OPENAI_DEFAULT_MODEL);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");

        let stream = concat!(
            "data: {\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"```sql\\nSELECT * FROM users\\n```\"}}]}\n\n",
            "data: {\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        )
        .as_bytes();
        let mut parser = SseParser::default();
        let mut state = StreamState::default();
        for e in parser.push(stream) {
            state.apply(AiProvider::OpenAi, &e).unwrap();
        }
        let answer = state.finish(Dialect::Postgres, true).unwrap();
        assert_eq!(answer.sql.as_deref(), Some("SELECT * FROM users"));
        assert_eq!(answer.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn extracts_sql_blocks() {
        assert_eq!(
            extract_sql("a\n```\nSELECT 2\n```\n```sql\nSELECT 1;\n```"),
            Some("SELECT 1;".into())
        );
        assert_eq!(extract_sql("```\nSELECT 2\n```"), Some("SELECT 2".into()));
        assert_eq!(extract_sql("no code"), None);
        assert_eq!(extract_sql("```sql\nSELECT 3"), Some("SELECT 3".into()));
    }

    #[test]
    fn error_body_message() {
        assert_eq!(
            error_message(
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#
            ),
            "bad"
        );
        assert_eq!(error_message("plain"), "plain");
    }

    #[test]
    fn local_provider_allows_missing_key_and_builds_openai_request() {
        let cfg = AiConfig {
            provider: AiProvider::Local,
            api_key: None,
            model: AiProvider::Local.default_model().into(),
            base_url: AiProvider::Local.default_base_url().into(),
            ..enabled()
        };
        assert_eq!(check_allowed(&cfg, &ctx()), Ok(String::new()));
        let p = build_prompt(
            &Task::ReviewSafety {
                sql: "DELETE FROM users;".into(),
            },
            &ctx(),
            &[],
        );
        assert!(p.user.contains("Production safety"));
        let body = request_body(&cfg, &p);
        assert_eq!(body["model"], LOCAL_DEFAULT_MODEL);
        assert_eq!(body["stream"], true);
    }
}
