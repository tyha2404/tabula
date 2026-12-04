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
const API_VERSION: &str = "2026-10-21";
/// Re-run a declined request on a fallback model chosen by the server.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_TOKENS: u32 = 16_000;

#[derive(Debug, Clone, PartialEq)]
pub struct AiConfig {
    pub enabled: bool,
    pub api_key: Option<String>,
    pub model: String,
    /// `low` | `medium` | `high` — thinking depth and token spend.
    pub effort: String,
    pub base_url: String,
    /// Allow requests from connections marked Production.
    pub allow_production: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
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
            AiError::MissingKey => write!(f, "no Claude API key — add one in Settings → AI"),
            AiError::ProductionBlocked => write!(
                f,
                "this is a Production connection; allow AI for Production in Settings → AI"
            ),
            AiError::Http { status, message } => write!(f, "Claude API error {status}: {message}"),
            AiError::Network(e) => write!(f, "cannot reach the Claude API: {e}"),
            AiError::Refused(why) => write!(f, "the model declined the request{why}"),
            AiError::Protocol(e) => write!(f, "unexpected reply from the Claude API: {e}"),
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
    /// Schema description from `tabula_sql::build_schema_context`.
    pub schema: String,
    pub production: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub system: String,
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

/// Build the prompt for `task`.
pub fn build_prompt(task: &Task, ctx: &AiContext) -> Prompt {
    let dialect = dialect_name(ctx.dialect);
    let mut system = format!(
        "You are the SQL assistant of Tabula, a database IDE. The user works with a \
         {dialect} database. Answer in the language the user writes in. When you give \
         SQL, put exactly one statement in a single ```sql fenced block, valid for \
         {dialect}, using only tables and columns from the schema below; say so if the \
         schema cannot answer the question instead of inventing names. Prefer read-only \
         queries unless the user asks for a change. Keep explanations short."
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
    };
    Prompt { system, user }
}

/// JSON body of the Messages request.
pub fn request_body(cfg: &AiConfig, prompt: &Prompt) -> Json {
    json!({
        "model": cfg.model,
        "max_tokens": MAX_TOKENS,
        "stream": true,
        "system": prompt.system,
        "messages": [{ "role": "user", "content": prompt.user }],
        "thinking": { "type": "adaptive" },
        "output_config": { "effort": cfg.effort },
        "fallbacks": "default",
    })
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
        _ => Err(AiError::MissingKey),
    }
}

/// Run `task`, calling `on_text` with each piece of text as it streams.
/// Needs a Tokio runtime.
pub async fn ask(
    cfg: &AiConfig,
    ctx: &AiContext,
    task: &Task,
    mut on_text: impl FnMut(&str),
) -> Result<Answer, AiError> {
    let key = check_allowed(cfg, ctx)?;
    let prompt = build_prompt(task, ctx);
    let url = format!("{}/v1/messages", cfg.base_url.trim_end_matches('/'));
    // reqwest is built without its own provider: use ring, like the drivers.
    // Fails harmlessly when a provider is already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let response = reqwest::Client::new()
        .post(url)
        .header("x-api-key", key)
        .header("anthropic-version", API_VERSION)
        .header("anthropic-beta", FALLBACK_BETA)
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
            if let Some(text) = state.apply(&event)? {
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
    pub fn apply(&mut self, event: &SseEvent) -> Result<Option<String>, AiError> {
        let data = &event.data;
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
            "error" => {
                return Err(AiError::Http {
                    status: 0,
                    message: data["error"]["message"]
                        .as_str()
                        .unwrap_or("stream error")
                        .to_owned(),
                });
            }
            _ => {}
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
        );
        assert!(p.system.contains("PostgreSQL"));
        assert!(p.system.contains("users(id int, name text)"));
        assert!(p.user.contains("tổng doanh thu theo tháng"));
        let body = request_body(&enabled(), &p);
        assert_eq!(body["model"], DEFAULT_MODEL);
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["messages"][0]["role"], "user");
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
                if let Some(t) = state.apply(&e).unwrap() {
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
        state.apply(&e).unwrap();
        assert!(matches!(
            state.finish(Dialect::Postgres, true),
            Err(AiError::Refused(_))
        ));
        let mut state = StreamState::default();
        let e = SseEvent {
            event: None,
            data: json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        };
        assert!(matches!(state.apply(&e), Err(AiError::Http { .. })));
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
}
