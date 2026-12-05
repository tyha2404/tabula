//! Metadata cache of the active data source: schemas, tables and columns,
//! shared by the explorer and code completion.
//!
//! The schema list and the current schema load on connect; each schema's
//! tables and columns load in one go the first time something needs them
//! (the current schema right away). `refresh` drops everything and reloads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::*;
use tabula_core::{Connection, DriverKind, ForeignKeyInfo, TableKind};
use tabula_meta::SchemaObjects;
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
    /// Foreign keys of each loaded schema (one row per column pair).
    foreign_keys: HashMap<String, Vec<ForeignKeyInfo>>,
    /// Introspected objects (tables with keys, views, routines, …) per
    /// schema, loaded on demand by [`Metadata::ensure_objects`].
    objects: HashMap<String, ObjectsState>,
    /// Bumped per introspection request, so a superseded one is dropped.
    objects_request: u64,
    /// Loading the schema list itself, or why it failed.
    pub status: MetaStatus,
}

/// Introspection state of one schema.
#[derive(Debug, Clone)]
pub enum ObjectsState {
    /// Being introspected (by request number).
    Loading(u64),
    Ready(Arc<SchemaObjects>),
    Failed(String),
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
            foreign_keys: HashMap::new(),
            objects: HashMap::new(),
            objects_request: 0,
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

    /// Foreign keys whose source or target is `schema.table`, grouped by
    /// constraint: `(outgoing, incoming)`.
    pub fn table_foreign_keys(
        &self,
        schema: &str,
        table: &str,
    ) -> (Vec<Vec<ForeignKeyInfo>>, Vec<Vec<ForeignKeyInfo>>) {
        let mut outgoing: BTreeMap<(String, String), Vec<ForeignKeyInfo>> = BTreeMap::new();
        let mut incoming: BTreeMap<(String, String), Vec<ForeignKeyInfo>> = BTreeMap::new();
        for fks in self.foreign_keys.values() {
            for fk in fks {
                let key = (fk.source_table.clone(), fk.constraint_name.clone());
                let from_here = self
                    .foreign_keys
                    .get(schema)
                    .is_some_and(|v| std::ptr::eq(v, fks))
                    && fk.source_table == table;
                if from_here {
                    outgoing.entry(key.clone()).or_default().push(fk.clone());
                }
                if fk.target_schema == schema && fk.target_table == table {
                    incoming.entry(key).or_default().push(fk.clone());
                }
            }
        }
        (
            outgoing.into_values().collect(),
            incoming.into_values().collect(),
        )
    }

    /// Schema of the foreign keys in [`Self::table_foreign_keys`]' incoming
    /// list (the schema whose list holds them).
    pub fn foreign_key_schema(&self, fk: &ForeignKeyInfo) -> Option<&str> {
        self.foreign_keys
            .iter()
            .find(|(_, v)| v.contains(fk))
            .map(|(s, _)| s.as_str())
    }

    /// Foreign keys of the loaded schemas, for the AI schema context.
    pub fn ai_foreign_keys(&self) -> Vec<tabula_sql::AiForeignKey> {
        self.foreign_keys
            .iter()
            .flat_map(|(schema, fks)| {
                fks.iter().map(move |fk| tabula_sql::AiForeignKey {
                    schema: schema.clone(),
                    table: fk.source_table.clone(),
                    column: fk.source_column.clone(),
                    target_schema: fk.target_schema.clone(),
                    target_table: fk.target_table.clone(),
                    target_column: fk.target_column.clone(),
                })
            })
            .collect()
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
        self.foreign_keys.clear();
        self.objects.clear();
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
                let fks = match conn.list_foreign_keys(&name).await {
                    Ok(fks) => fks,
                    Err(e) => {
                        tracing::warn!("cannot list foreign keys of {name}: {e}");
                        Vec::new()
                    }
                };
                Ok((tables, columns, fks))
            })
            .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading.remove(&schema);
                match result {
                    Ok((tables, columns, fks)) => {
                        this.foreign_keys.insert(schema.clone(), fks);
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

impl Metadata {
    /// The introspected objects of `schema`, if requested.
    pub fn objects(&self, schema: &str) -> Option<&ObjectsState> {
        self.objects.get(schema)
    }

    /// Introspect `schema` (tables with keys and indexes, views, routines,
    /// sequences, triggers) unless it is cached, loading or failed.
    pub fn ensure_objects(&mut self, schema: &str, cx: &mut Context<Self>) {
        let Some(conn) = self.conn.clone() else {
            return;
        };
        if self.objects.contains_key(schema) {
            return;
        }
        self.objects_request += 1;
        let request = self.objects_request;
        self.objects
            .insert(schema.to_owned(), ObjectsState::Loading(request));
        cx.notify();
        let generation = self.generation;
        let schema = schema.to_owned();
        cx.spawn(async move |this, cx| {
            let name = schema.clone();
            let result = runtime::run(async move {
                tabula_introspect::introspect_schema(conn.as_ref(), &name).await
            })
            .await;
            this.update(cx, |this, cx| {
                if this.generation != generation
                    || !matches!(this.objects.get(&schema), Some(ObjectsState::Loading(r)) if *r == request)
                {
                    return;
                }
                let state = match result {
                    Ok(objects) => ObjectsState::Ready(Arc::new(objects)),
                    Err(e) => ObjectsState::Failed(e.to_string()),
                };
                this.objects.insert(schema, state);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reload one schema (its tables and columns, and its objects if they
    /// were introspected), after DDL changed it.
    pub fn refresh_schema(&mut self, schema: &str, cx: &mut Context<Self>) {
        let had_objects = self.objects.remove(schema).is_some();
        self.errors.remove(schema);
        let catalog = Arc::make_mut(&mut self.catalog);
        if let Some(s) = catalog.schemas.iter_mut().find(|s| s.name == schema) {
            s.tables = None;
        }
        self.loading.remove(schema);
        self.ensure_schema(schema, cx);
        if had_objects {
            self.ensure_objects(schema, cx);
        }
        cx.notify();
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
