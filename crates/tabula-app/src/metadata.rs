//! Metadata cache of the active data source: schemas, tables and columns,
//! shared by the explorer and code completion.
//!
//! The schema list and the current schema load on connect; each schema's
//! tables and columns load in one go the first time something needs them
//! (the current schema right away). `refresh` drops everything and reloads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::*;
use tabula_core::{Connection, DriverKind, TableKind};
use tabula_sql::{Catalog, ColumnMeta, Dialect, SchemaMeta, TableMeta};

use crate::runtime;

pub struct Metadata {
    conn: Option<Arc<dyn Connection>>,
    kind: Option<DriverKind>,
    /// Bumped on every reset so late results of an old connection are dropped.
    generation: u64,
    catalog: Arc<Catalog>,
    loading: HashSet<String>,
    errors: HashMap<String, String>,
    /// Loading the schema list itself, or why it failed.
    pub status: MetaStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaStatus {
    Disconnected,
    Loading,
    Ready,
    Failed(String),
}

impl Metadata {
    pub fn new() -> Self {
        Self {
            conn: None,
            kind: None,
            generation: 0,
            catalog: Arc::default(),
            loading: HashSet::new(),
            errors: HashMap::new(),
            status: MetaStatus::Disconnected,
        }
    }

    /// A cheap snapshot for completion.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.catalog.clone()
    }

    pub fn dialect(&self) -> Dialect {
        dialect_of(self.kind)
    }

    pub fn is_loading(&self, schema: &str) -> bool {
        self.loading.contains(schema)
    }

    pub fn error(&self, schema: &str) -> Option<&str> {
        self.errors.get(schema).map(String::as_str)
    }

    pub fn connection(&self) -> Option<Arc<dyn Connection>> {
        self.conn.clone()
    }

    pub fn quote_ident(&self, ident: &str) -> String {
        match &self.conn {
            Some(conn) => conn.quote_ident(ident),
            None => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// A session for this cache is being opened.
    pub fn set_connecting(&mut self, cx: &mut Context<Self>) {
        self.status = MetaStatus::Loading;
        cx.notify();
    }

    /// The session for this cache could not be opened.
    pub fn set_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.status = MetaStatus::Failed(message);
        cx.notify();
    }

    pub fn set_connection(&mut self, conn: Option<Arc<dyn Connection>>, cx: &mut Context<Self>) {
        self.kind = conn.as_ref().map(|c| c.kind());
        self.conn = conn;
        self.reset(cx);
    }

    /// Forget everything and reload from the server.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.catalog = Arc::default();
        self.loading.clear();
        self.errors.clear();
        let Some(conn) = self.conn.clone() else {
            self.status = MetaStatus::Disconnected;
            cx.notify();
            return;
        };
        self.status = MetaStatus::Loading;
        cx.notify();

        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = runtime::run(async move {
                let schemas = conn.list_schemas().await?;
                let current = conn.current_schema().await.unwrap_or(None);
                Ok((schemas, current))
            })
            .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok((schemas, current)) => {
                        this.catalog = Arc::new(Catalog {
                            default_schema: current.clone(),
                            schemas: schemas
                                .into_iter()
                                .map(|name| SchemaMeta { name, tables: None })
                                .collect(),
                        });
                        this.status = MetaStatus::Ready;
                        if let Some(current) = current {
                            this.ensure_schema(&current, cx);
                        }
                    }
                    Err(e) => this.status = MetaStatus::Failed(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Load a schema's tables and columns unless they are cached or loading.
    pub fn ensure_schema(&mut self, schema: &str, cx: &mut Context<Self>) {
        let Some(conn) = self.conn.clone() else {
            return;
        };
        let known = self.catalog.schema(schema);
        if known.is_none_or(|s| s.tables.is_some())
            || self.loading.contains(schema)
            || self.errors.contains_key(schema)
        {
            return;
        }
        let schema = known.map(|s| s.name.clone()).unwrap_or_default();
        self.loading.insert(schema.clone());
        cx.notify();

        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let name = schema.clone();
            let result = runtime::run(async move {
                let tables = conn.list_tables(&name).await?;
                // Columns are a bonus: keep the tables if they fail.
                let columns = match conn.list_columns(&name).await {
                    Ok(columns) => columns,
                    Err(e) => {
                        tracing::warn!("cannot list columns of {name}: {e}");
                        Vec::new()
                    }
                };
                Ok((tables, columns))
            })
            .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading.remove(&schema);
                match result {
                    Ok((tables, columns)) => {
                        let mut by_table: BTreeMap<String, Vec<ColumnMeta>> = BTreeMap::new();
                        for c in columns {
                            by_table.entry(c.table).or_default().push(ColumnMeta {
                                name: c.name,
                                type_name: c.type_name,
                                nullable: c.nullable,
                                primary_key: c.primary_key,
                            });
                        }
                        let tables = tables
                            .into_iter()
                            .map(|t| TableMeta {
                                columns: by_table.remove(&t.name).unwrap_or_default(),
                                view: matches!(
                                    t.kind,
                                    TableKind::View | TableKind::MaterializedView
                                ),
                                name: t.name,
                            })
                            .collect();
                        let catalog = Arc::make_mut(&mut this.catalog);
                        if let Some(s) = catalog.schemas.iter_mut().find(|s| s.name == schema) {
                            s.tables = Some(tables);
                        }
                    }
                    Err(e) => {
                        this.errors.insert(schema, e.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

pub fn dialect_of(kind: Option<DriverKind>) -> Dialect {
    match kind {
        Some(DriverKind::Postgres) => Dialect::Postgres,
        Some(DriverKind::MySql) => Dialect::MySql,
        Some(DriverKind::Sqlite) => Dialect::Sqlite,
        None => Dialect::Generic,
    }
}
