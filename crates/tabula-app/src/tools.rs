//! Tool tabs: views other than consoles (DDL viewer, ER diagram, schema
//! compare, sessions…) shown in the workspace's tab strip.
//!
//! A tool is any view that emits [`ToolEvent`]. Open one with
//! `Workspace::open_tool`; tools reach the database through the
//! [`ToolContext`] they are given when created.

use std::sync::Arc;

use gpui_kit::*;
use tabula_core::{Connection, DriverKind, Error};
use tabula_sql::Dialect;

use crate::connections::Source;
use crate::databases::Databases;

/// What a tool asks of the workspace.
#[derive(Debug, Clone)]
pub enum ToolEvent {
    /// Put SQL in a console (a new one named `title`, or the active one
    /// when `title` is `None`), optionally running it.
    OpenInConsole {
        title: Option<String>,
        sql: String,
        run: bool,
    },
    /// The tool's title changed.
    TitleChanged(SharedString),
}

/// One open tool tab.
pub struct ToolTab {
    /// Identity: opening a tool with the same key focuses the existing tab.
    pub key: String,
    pub title: SharedString,
    pub view: AnyView,
    pub _subscription: Subscription,
}

/// What a tool needs to talk to the connected server.
#[derive(Clone)]
pub struct ToolContext {
    pub source: Arc<Source>,
    pub databases: Entity<Databases>,
}

impl ToolContext {
    pub fn kind(&self) -> DriverKind {
        self.source.kind
    }

    pub fn dialect(&self) -> Dialect {
        dialect_of(self.source.kind)
    }

    /// Open a dedicated session (on `database`, or the configured one).
    pub async fn open(&self, database: Option<String>) -> Result<Arc<dyn Connection>, Error> {
        self.source
            .open_database(database)
            .await
            .map(|(conn, _)| conn)
    }
}

pub fn dialect_of(kind: DriverKind) -> Dialect {
    match kind {
        DriverKind::Postgres => Dialect::Postgres,
        DriverKind::MySql => Dialect::MySql,
        DriverKind::Sqlite => Dialect::Sqlite,
    }
}
