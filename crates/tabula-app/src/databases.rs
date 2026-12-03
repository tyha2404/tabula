//! Databases of the active connection and their metadata caches.
//!
//! PostgreSQL keeps databases apart (one session each), so each database
//! gets its own [`Metadata`], opened the first time something needs it. On
//! MySQL databases are schemas of one catalog, and SQLite has one file:
//! there a single shared cache serves every console.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::*;
use tabula_core::{Connection, DriverKind};

use crate::connections::Source;
use crate::metadata::Metadata;
use crate::runtime;

/// MySQL schemas that are not user databases.
const MYSQL_SYSTEM: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

pub struct Databases {
    source: Option<Arc<Source>>,
    /// Database of the main session.
    default: Option<String>,
    /// Databases offered to consoles (and, on PostgreSQL, in the explorer).
    names: Vec<String>,
    /// Cache per database (PostgreSQL) or one under `""`.
    metas: HashMap<String, Entity<Metadata>>,
    /// Used while disconnected.
    empty: Entity<Metadata>,
    generation: u64,
}

impl Databases {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            source: None,
            default: None,
            names: Vec::new(),
            metas: HashMap::new(),
            empty: cx.new(|_| Metadata::new()),
            generation: 0,
        }
    }

    pub fn kind(&self) -> Option<DriverKind> {
        self.source.as_ref().map(|s| s.kind)
    }

    /// The explorer shows a database level (PostgreSQL with "show all").
    pub fn multi(&self) -> bool {
        self.kind() == Some(DriverKind::Postgres)
            && self.source.as_ref().is_some_and(|s| s.show_all_databases)
    }

    /// Consoles can switch database.
    pub fn switchable(&self) -> bool {
        matches!(self.kind(), Some(DriverKind::Postgres | DriverKind::MySql))
            && self.names.len() > 1
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref()
    }

    /// Cache key of a database: per database on PostgreSQL, shared otherwise.
    fn key(&self, database: Option<&str>) -> String {
        if self.kind() == Some(DriverKind::Postgres) {
            database
                .or(self.default.as_deref())
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        }
    }

    /// Point at a new connection (with its first session) or none.
    pub fn set_source(
        &mut self,
        source: Option<(Arc<Source>, Arc<dyn Connection>)>,
        cx: &mut Context<Self>,
    ) {
        self.generation += 1;
        self.metas.clear();
        self.names.clear();
        self.default = None;
        self.empty.update(cx, |m, cx| m.set_connection(None, cx));
        let Some((source, conn)) = source else {
            self.source = None;
            cx.notify();
            return;
        };
        self.default = source.database.clone();
        self.source = Some(source.clone());
        let meta = cx.new(|cx| {
            let mut m = Metadata::new();
            m.set_connection(Some(conn.clone()), cx);
            m
        });
        let key = self.key(None);
        self.metas.insert(key, meta);
        self.reload_names(conn, cx);
        cx.notify();
    }

    fn reload_names(&mut self, conn: Arc<dyn Connection>, cx: &mut Context<Self>) {
        let kind = self.kind();
        let show_all = self.multi();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = runtime::run(async move {
                let current = conn.current_database().await.unwrap_or(None);
                let names = match kind {
                    Some(DriverKind::Postgres) if show_all => conn.list_databases().await?,
                    Some(DriverKind::MySql) => conn
                        .list_schemas()
                        .await?
                        .into_iter()
                        .filter(|s| !MYSQL_SYSTEM.contains(&s.to_ascii_lowercase().as_str()))
                        .collect(),
                    _ => Vec::new(),
                };
                Ok((current, names))
            })
            .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok((current, mut names)) => {
                        if this.default.is_none() {
                            this.default = current.clone();
                            // The main cache was filed under "" before the
                            // server told us its database.
                            if kind == Some(DriverKind::Postgres)
                                && let (Some(name), Some(meta)) = (current, this.metas.remove(""))
                            {
                                this.metas.insert(name, meta);
                            }
                        }
                        if let Some(d) = &this.default
                            && !names.contains(d)
                            && kind == Some(DriverKind::Postgres)
                        {
                            names.insert(0, d.clone());
                        }
                        if names.is_empty()
                            && let Some(d) = &this.default
                        {
                            names.push(d.clone());
                        }
                        this.names = names;
                    }
                    Err(e) => tracing::warn!("cannot list databases: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The cache for `database` (`None`: the default), opening a session
    /// for it on first use.
    pub fn metadata(&mut self, database: Option<&str>, cx: &mut Context<Self>) -> Entity<Metadata> {
        let Some(source) = self.source.clone() else {
            return self.empty.clone();
        };
        let key = self.key(database);
        if let Some(meta) = self.metas.get(&key) {
            return meta.clone();
        }
        let meta = cx.new(|cx| {
            let mut m = Metadata::new();
            m.set_connecting(cx);
            m
        });
        self.metas.insert(key.clone(), meta.clone());
        let target = meta.clone();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = source.open_database(Some(key)).await;
            let current = this.update(cx, |this, _| this.generation == generation);
            if !matches!(current, Ok(true)) {
                return;
            }
            target.update(cx, |m, cx| match result {
                Ok((conn, _)) => m.set_connection(Some(conn), cx),
                Err(e) => m.set_failed(e.to_string(), cx),
            });
        })
        .detach();
        cx.notify();
        meta
    }

    /// The cache for `database` if it already exists (no session opened).
    pub fn existing(&self, database: Option<&str>) -> Option<Entity<Metadata>> {
        self.source.as_ref()?;
        self.metas.get(&self.key(database)).cloned()
    }

    /// The main session's cache (or an empty one when disconnected).
    pub fn default_metadata(&self) -> Entity<Metadata> {
        self.existing(None).unwrap_or_else(|| self.empty.clone())
    }

    /// Reload the database list and every cache.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let metas: Vec<_> = self.metas.values().cloned().collect();
        for meta in metas {
            meta.update(cx, |m, cx| m.refresh(cx));
        }
        if let Some(conn) = self.existing(None).and_then(|m| m.read(cx).connection()) {
            self.reload_names(conn, cx);
        }
        cx.notify();
    }
}
