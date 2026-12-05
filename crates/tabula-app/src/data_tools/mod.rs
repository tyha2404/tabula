//! Data tools (S10 / S12): Schema Compare, Data Compare, Import wizard and
//! Data Transfer tool tabs.

#[cfg(test)]
mod compare_db_tests;
mod data_compare;
mod endpoint;
mod export;
mod import;
mod logic;
mod multi;
pub(crate) mod presets;
mod schema_compare;
mod sql_diff;
mod transfer;

use std::sync::Arc;

use futures::StreamExt as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::*;
use tabula_core::{Connection, DriverKind, QueryEvent, Row};

use crate::tools::ToolContext;
use crate::workspace::Workspace;

/// Ask before a data tool writes to a Production connection (other
/// environments run `on_ok` straight away).
pub(crate) fn confirm_production(
    window: &mut Window,
    cx: &mut App,
    production: bool,
    description: String,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    if !production {
        return on_ok(window, cx);
    }
    let on_ok = std::rc::Rc::new(on_ok);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let on_ok = on_ok.clone();
        alert
            .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
            .title("Write to PRODUCTION?")
            .description(description.clone())
            .show_cancel(true)
            .ok_text("Run")
            .on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
    });
}

/// Run one statement, returning its rows.
pub(crate) async fn query(conn: &dyn Connection, sql: &str) -> tabula_core::Result<Vec<Row>> {
    let mut stream = conn.execute(sql, 1000).await?;
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(batch) = event? {
            rows.extend(batch);
        }
    }
    Ok(rows)
}

/// Run `statements` in order; inside one transaction where DDL is
/// transactional (PostgreSQL, SQLite), rolled back on the first error.
/// Returns how many statements ran.
pub(crate) async fn run_script(
    conn: Arc<dyn Connection>,
    statements: Vec<String>,
) -> tabula_core::Result<usize> {
    let transactional = matches!(conn.kind(), DriverKind::Postgres | DriverKind::Sqlite);
    if transactional {
        query(&*conn, conn.begin_statement()).await?;
    }
    for (i, stmt) in statements.iter().enumerate() {
        if let Err(e) = query(&*conn, stmt).await {
            if transactional {
                let _ = query(&*conn, "ROLLBACK").await;
            }
            let prefix = if transactional {
                "rolled back"
            } else {
                "stopped (MySQL DDL is not transactional; earlier statements stay applied)"
            };
            return Err(tabula_core::Error::Config(format!(
                "statement {} of {} failed, {prefix}: {e}\n{stmt}",
                i + 1,
                statements.len()
            )));
        }
    }
    if transactional {
        query(&*conn, "COMMIT").await?;
    }
    Ok(statements.len())
}

impl Workspace {
    fn data_tool_context(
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

    pub fn open_schema_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.data_tool_context(window, cx) else {
            return;
        };
        self.open_tool(
            "schema-compare",
            "Schema Compare",
            window,
            cx,
            move |window, cx| cx.new(|cx| schema_compare::SchemaComparePanel::new(ctx, window, cx)),
        );
    }

    pub fn open_data_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.data_tool_context(window, cx) else {
            return;
        };
        self.open_tool(
            "data-compare",
            "Data Compare",
            window,
            cx,
            move |window, cx| cx.new(|cx| data_compare::DataComparePanel::new(ctx, window, cx)),
        );
    }

    /// SQL Diff needs no connection: it compares console texts.
    pub fn open_sql_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity().downgrade();
        let consoles = self.console_sources(cx);
        self.open_tool("sql-diff", "SQL Diff", window, cx, move |window, cx| {
            cx.new(|cx| sql_diff::SqlDiffPanel::new(workspace, consoles, window, cx))
        });
    }

    pub fn open_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.data_tool_context(window, cx) else {
            return;
        };
        self.open_tool("import", "Import Data", window, cx, move |window, cx| {
            cx.new(|cx| import::ImportPanel::new(ctx, window, cx))
        });
    }

    /// "Export Data…" from the Tools menu: the active console's statement.
    pub fn open_export_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_export(String::new(), None, None, window, cx);
    }

    /// Export every row of `sql` (on `database`) to a file.
    pub fn open_export(
        &mut self,
        sql: String,
        database: Option<String>,
        table: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ctx) = self.data_tool_context(window, cx) else {
            return;
        };
        let title = match &table {
            Some(t) => format!("Export {t}"),
            None => "Export Data".to_string(),
        };
        let key = format!("export:{}:{sql}", database.clone().unwrap_or_default());
        self.open_tool(key, title, window, cx, move |window, cx| {
            let request = export::ExportRequest {
                sql,
                database,
                table,
            };
            cx.new(|cx| export::ExportPanel::new(ctx, request, window, cx))
        });
    }

    pub fn open_data_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.data_tool_context(window, cx) else {
            return;
        };
        self.open_tool(
            "data-transfer",
            "Data Transfer",
            window,
            cx,
            move |window, cx| cx.new(|cx| transfer::TransferPanel::new(ctx, window, cx)),
        );
    }
}
