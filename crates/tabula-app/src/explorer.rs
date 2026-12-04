//! Left panel: databases, schemas, tables and columns of the active
//! connection, read from the metadata caches.
//!
//! With "show all databases" on PostgreSQL the tree starts with the
//! server's databases; each opens its own session the first time it is
//! expanded. Elsewhere it starts with the schemas. A schema's objects are
//! fetched the first time it is expanded (the current schema right after
//! connecting). Only expanded nodes get real children, so huge servers stay
//! cheap to rebuild.

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use tabula_core::DriverKind;
use tabula_sql::TableMeta;

use crate::databases::Databases;
use crate::metadata::{MetaStatus, Metadata, ObjectsState};
use crate::objects::{
    DmlKind, ObjectAction, ObjectKind, ObjectRef, catalog_table, dml_sql, group_objects,
};

/// Separates the parts of a tree item id (never appears in identifiers we show).
const SEP: char = '\u{1f}';

pub enum ExplorerEvent {
    /// The user double-clicked a table or view. `database` is set when the
    /// tree shows databases.
    OpenTable {
        database: Option<String>,
        schema: String,
        table: String,
    },
    /// The user focused a database (to work in it) or left the focus.
    Focus(Option<String>),
    /// A context-menu action on a database object.
    Object(ObjectAction),
}

/// Schemas a table search does not load on its own.
const SYSTEM_SCHEMAS: [&str; 4] = [
    "pg_catalog",
    "information_schema",
    "mysql",
    "performance_schema",
];

/// A schema to load after a rebuild (and whether to introspect it too).
type Reload = (Entity<Metadata>, String, bool);

fn is_system_schema(name: &str) -> bool {
    SYSTEM_SCHEMAS.contains(&name) || name.starts_with("pg_toast") || name.starts_with("pg_temp")
}

pub struct Explorer {
    tree: Entity<TreeState>,
    databases: Entity<Databases>,
    /// Ids of expanded database, schema, group and table nodes.
    expanded: HashSet<String>,
    /// Schemas opened at least once (their Tables group starts open).
    opened_schemas: HashSet<String>,
    /// The default database was expanded once after connecting.
    auto_expanded: bool,
    /// Metadata caches being observed, by database key.
    watched: HashMap<String, Subscription>,
    search: Entity<InputState>,
    /// The top-level node (a database, or a schema when there is no
    /// database level) the tree is narrowed to.
    focus: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for Explorer {}

/// `tag␟part␟part…`
fn node_id(tag: char, parts: &[&str]) -> String {
    let mut id = tag.to_string();
    for p in parts {
        id.push(SEP);
        id.push_str(p);
    }
    id
}

impl Explorer {
    pub fn new(databases: Entity<Databases>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search…"));
        let subscriptions = vec![
            cx.subscribe_in(
                &search,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change => this.rebuild(cx),
                        // Enter focuses the only (or first) matching database.
                        InputEvent::PressEnter { .. } if this.focus.is_none() => {
                            if let Some(first) = this.top_level_matches(cx).into_iter().next() {
                                this.set_focus(Some(first), window, cx);
                            }
                        }
                        _ => {}
                    }
                },
            ),
            cx.subscribe_in(&tree, window, |this, _, event, _, cx| match event {
                TreeEvent::Expanded(id) => this.set_expanded(id, true, cx),
                TreeEvent::Collapsed(id) => this.set_expanded(id, false, cx),
            }),
            cx.observe(&databases, |this, _, cx| this.rebuild(cx)),
        ];
        Self {
            tree,
            databases,
            expanded: HashSet::new(),
            opened_schemas: HashSet::new(),
            auto_expanded: false,
            watched: HashMap::new(),
            search,
            focus: None,
            _subscriptions: subscriptions,
        }
    }

    /// Forget expanded nodes and observed caches (on connect / disconnect).
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.expanded.clear();
        self.opened_schemas.clear();
        self.watched.clear();
        self.auto_expanded = false;
        self.focus = None;
        self.rebuild(cx);
    }

    /// Top-level nodes are databases (PostgreSQL "show all") or schemas.
    fn top_level_names(&self, cx: &mut Context<Self>) -> Vec<String> {
        if self.databases.read(cx).multi() {
            self.databases.read(cx).names().to_vec()
        } else {
            let meta = self.databases.read(cx).default_metadata();
            meta.read(cx)
                .catalog()
                .schemas
                .iter()
                .map(|s| s.name.clone())
                .collect()
        }
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().trim().to_lowercase()
    }

    fn top_level_matches(&self, cx: &mut Context<Self>) -> Vec<String> {
        let query = self.query(cx);
        self.top_level_names(cx)
            .into_iter()
            .filter(|n| n.to_lowercase().contains(&query))
            .collect()
    }

    /// Narrow the tree to one database (or schema), or show everything.
    pub fn set_focus(
        &mut self,
        focus: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if focus == self.focus {
            return;
        }
        self.focus = focus.clone();
        if let Some(name) = &focus {
            // Show the focused node's contents.
            let id = if self.databases.read(cx).multi() {
                node_id('d', &[name])
            } else {
                node_id('s', &["", name])
            };
            self.set_expanded(&id, true, cx);
        }
        self.search.update(cx, |s, cx| {
            // The box searches tables once focused.
            let placeholder = match &focus {
                Some(name) => format!("Search tables in {name}…"),
                None => "Search…".to_string(),
            };
            s.set_placeholder(placeholder, window, cx);
            s.set_value("", window, cx);
        });
        // Is the focused node a database (consoles can switch to it)?
        let d = self.databases.read(cx);
        let is_database = d.multi() || d.kind() == Some(DriverKind::MySql);
        if is_database || focus.is_none() {
            cx.emit(ExplorerEvent::Focus(focus.filter(|_| is_database)));
        }
        self.rebuild(cx);
    }

    /// The cache of `db` ("" = default), opening its session if needed.
    fn metadata(&mut self, db: &str, cx: &mut Context<Self>) -> Entity<Metadata> {
        let database = (!db.is_empty()).then_some(db);
        let meta = self.databases.update(cx, |d, cx| d.metadata(database, cx));
        self.watch(db, &meta, cx);
        meta
    }

    fn watch(&mut self, db: &str, meta: &Entity<Metadata>, cx: &mut Context<Self>) {
        if !self.watched.contains_key(db) {
            let sub = cx.observe(meta, |this, _, cx| this.rebuild(cx));
            self.watched.insert(db.to_owned(), sub);
        }
    }

    fn set_expanded(&mut self, id: &str, expanded: bool, cx: &mut Context<Self>) {
        if expanded {
            self.expanded.insert(id.to_owned());
        } else {
            self.expanded.remove(id);
        }
        let mut parts = id.split(SEP);
        match (parts.next(), parts.next(), parts.next()) {
            (Some("d"), Some(db), None) if expanded => {
                self.metadata(db, cx);
            }
            (Some("s"), Some(db), Some(schema)) if expanded => {
                if self.opened_schemas.insert(id.to_owned()) {
                    self.expanded
                        .insert(node_id('g', &[db, schema, ObjectKind::Table.key()]));
                }
                let schema = schema.to_owned();
                self.metadata(db, cx).update(cx, |m, cx| {
                    m.ensure_schema(&schema, cx);
                    m.ensure_objects(&schema, cx);
                });
            }
            _ => {}
        }
        self.rebuild(cx);
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let (multi, names, default) = {
            let d = self.databases.read(cx);
            (
                d.multi(),
                d.names().to_vec(),
                d.default_name().map(str::to_owned),
            )
        };
        let query = self.query(cx);
        let mut items = Vec::new();
        let mut reload: Vec<Reload> = Vec::new();
        match (multi, self.focus.clone()) {
            // Focused database: its schemas at the top; the box finds tables.
            (true, Some(db)) => {
                let meta = self.metadata(&db, cx);
                items = self.schema_nodes(&db, &meta, None, &query, &mut reload, cx);
            }
            // Focused schema (no database level): its tables at the top.
            (false, Some(schema)) => {
                let meta = self.databases.read(cx).default_metadata();
                self.watch("", &meta, cx);
                items = self.schema_nodes("", &meta, Some(&schema), &query, &mut reload, cx);
            }
            (true, None) => {
                // Open the database we are connected to.
                if !self.auto_expanded
                    && let Some(default) = &default
                {
                    self.auto_expanded = true;
                    self.expanded.insert(node_id('d', &[default]));
                }
                for name in names.iter().filter(|n| n.to_lowercase().contains(&query)) {
                    let id = node_id('d', &[name]);
                    let open = self.expanded.contains(&id);
                    let children = if !open {
                        vec![TreeItem::new(node_id('p', &[name]), "…").disabled(true)]
                    } else {
                        let meta = self.metadata(name, cx);
                        self.schema_nodes(name, &meta, None, "", &mut reload, cx)
                    };
                    let label = if Some(name) == default.as_ref() {
                        format!("{name}  (default)")
                    } else {
                        name.clone()
                    };
                    items.push(TreeItem::new(id, label).expanded(open).children(children));
                }
            }
            (false, None) => {
                let meta = self.databases.read(cx).default_metadata();
                self.watch("", &meta, cx);
                items = self.schema_nodes("", &meta, None, "", &mut reload, cx);
                // The box filters the schemas themselves.
                if !query.is_empty() {
                    items.retain(|item| item.label.to_lowercase().contains(&query));
                }
            }
        }
        self.tree.update(cx, |tree, cx| tree.set_items(items, cx));
        for (meta, schema, objects) in reload {
            meta.update(cx, |m, cx| {
                m.ensure_schema(&schema, cx);
                if objects {
                    m.ensure_objects(&schema, cx);
                }
            });
        }
        cx.notify();
    }

    /// Table nodes of one schema, those matching `query` when it is set.
    fn table_nodes(
        &self,
        db: &str,
        schema: &str,
        tables: &[TableMeta],
        query: &str,
    ) -> Vec<TreeItem> {
        tables
            .iter()
            .filter(|t| query.is_empty() || t.name.to_lowercase().contains(query))
            .map(|t| self.table_node(db, schema, t, if t.view { 'v' } else { 't' }))
            .collect()
    }

    /// A table, view or materialized view (`tag`) with its columns.
    fn table_node(&self, db: &str, schema: &str, t: &TableMeta, tag: char) -> TreeItem {
        let id = node_id(tag, &[db, schema, &t.name]);
        let open = self.expanded.contains(&id);
        let columns: Vec<TreeItem> = if t.columns.is_empty() {
            Vec::new()
        } else if !open {
            vec![TreeItem::new(node_id('q', &[db, schema, &t.name]), "…").disabled(true)]
        } else {
            t.columns
                .iter()
                .map(|c| {
                    let tag = if c.primary_key { 'k' } else { 'c' };
                    TreeItem::new(
                        node_id(tag, &[db, schema, &t.name, &c.name]),
                        format!("{}  {}", c.name, c.type_name),
                    )
                })
                .collect()
        };
        TreeItem::new(id, t.name.clone())
            .expanded(open)
            .children(columns)
    }

    /// A schema's objects grouped by kind (Tables, Views, …) with counts.
    fn group_nodes(
        &self,
        db: &str,
        schema: &str,
        tables: &[TableMeta],
        objects: Option<&ObjectsState>,
        cx: &App,
    ) -> Vec<TreeItem> {
        let Some(driver) = self.databases.read(cx).kind() else {
            return Vec::new();
        };
        let ready = match objects {
            Some(ObjectsState::Ready(o)) => Some(o.as_ref()),
            _ => None,
        };
        group_objects(driver, tables, ready)
            .into_iter()
            .map(|group| {
                let kind = group.kind;
                let id = node_id('g', &[db, schema, kind.key()]);
                let open = self.expanded.contains(&id);
                // Kinds only introspection knows about.
                let from_objects = !matches!(kind, ObjectKind::Table | ObjectKind::View);
                let pending: Option<TreeItem> = match objects {
                    _ if !from_objects => None,
                    Some(ObjectsState::Failed(e)) => Some(
                        TreeItem::new(
                            node_id('e', &[db, schema, kind.key()]),
                            format!("Error: {e}"),
                        )
                        .disabled(true),
                    ),
                    Some(ObjectsState::Ready(_)) => None,
                    _ => Some(
                        TreeItem::new(node_id('l', &[db, schema, kind.key()]), "Loading…")
                            .disabled(true),
                    ),
                };
                let label = if pending.is_some() {
                    kind.group_title().to_owned()
                } else {
                    group.title()
                };
                let children: Vec<TreeItem> = if let Some(p) = pending {
                    vec![p]
                } else if group.items.is_empty() {
                    Vec::new()
                } else if !open {
                    vec![TreeItem::new(node_id('p', &[db, schema, kind.key()]), "…").disabled(true)]
                } else {
                    group
                        .items
                        .iter()
                        .map(|item| match kind {
                            ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView => {
                                let tag = match kind {
                                    ObjectKind::Table => 't',
                                    ObjectKind::View => 'v',
                                    _ => 'm',
                                };
                                match tables.iter().find(|t| t.name == item.name) {
                                    Some(t) => self.table_node(db, schema, t, tag),
                                    None => TreeItem::new(
                                        node_id(tag, &[db, schema, &item.name]),
                                        item.label.clone(),
                                    ),
                                }
                            }
                            ObjectKind::Routine => TreeItem::new(
                                node_id(
                                    'f',
                                    &[db, schema, &item.name, item.extra.as_deref().unwrap_or("")],
                                ),
                                item.label.clone(),
                            ),
                            ObjectKind::Sequence => TreeItem::new(
                                node_id('u', &[db, schema, &item.name]),
                                item.label.clone(),
                            ),
                            ObjectKind::Trigger => TreeItem::new(
                                node_id(
                                    'r',
                                    &[db, schema, &item.name, item.extra.as_deref().unwrap_or("")],
                                ),
                                item.label.clone(),
                            ),
                        })
                        .collect()
                };
                TreeItem::new(id, label).expanded(open).children(children)
            })
            .collect()
    }

    /// Schema nodes of one database (`db` = "" for the default). With
    /// `only` the tables of that schema are returned instead. A non-empty
    /// `query` keeps matching tables (loading the schemas it needs) and
    /// opens the schemas that have some.
    fn schema_nodes(
        &self,
        db: &str,
        meta: &Entity<Metadata>,
        only: Option<&str>,
        query: &str,
        reload: &mut Vec<Reload>,
        cx: &App,
    ) -> Vec<TreeItem> {
        let m = meta.read(cx);
        let placeholder = |id: String| vec![TreeItem::new(id, "…").disabled(true)];
        match &m.status {
            MetaStatus::Disconnected => return Vec::new(),
            MetaStatus::Loading if m.catalog().schemas.is_empty() => {
                return vec![TreeItem::new(node_id('l', &[db]), "Loading…").disabled(true)];
            }
            MetaStatus::Failed(_) if db.is_empty() => return Vec::new(),
            MetaStatus::Failed(e) => {
                return vec![
                    TreeItem::new(node_id('e', &[db]), format!("Error: {e}")).disabled(true),
                ];
            }
            _ => {}
        }
        let catalog = m.catalog();
        let searching = !query.is_empty();
        let mut items = Vec::new();
        for schema in &catalog.schemas {
            let s = schema.name.as_str();
            if only.is_some_and(|o| o != s) {
                continue;
            }
            let schema_id = node_id('s', &[db, s]);
            let wanted = self.expanded.contains(&schema_id)
                || only.is_some()
                || (searching && !is_system_schema(s));
            let want_objects = wanted && !searching && m.objects(s).is_none();
            if want_objects
                || (wanted && schema.tables.is_none() && !m.is_loading(s) && m.error(s).is_none())
            {
                reload.push((meta.clone(), s.to_owned(), want_objects));
            }
            let children: Vec<TreeItem> = if !wanted {
                if searching {
                    continue; // system schemas stay out of searches
                }
                placeholder(node_id('p', &[db, s]))
            } else if let Some(e) = m.error(s) {
                vec![TreeItem::new(node_id('e', &[db, s]), format!("Error: {e}")).disabled(true)]
            } else {
                match &schema.tables {
                    None => {
                        vec![TreeItem::new(node_id('l', &[db, s]), "Loading…").disabled(true)]
                    }
                    Some(tables) if !searching => self.group_nodes(db, s, tables, m.objects(s), cx),
                    Some(tables) => {
                        let nodes = self.table_nodes(db, s, tables, query);
                        if nodes.is_empty() {
                            if searching {
                                continue;
                            }
                            vec![
                                TreeItem::new(node_id('n', &[db, s]), "(no tables)").disabled(true),
                            ]
                        } else {
                            nodes
                        }
                    }
                }
            };
            if only.is_some() {
                return children;
            }
            let open = self.expanded.contains(&schema_id) || searching;
            items.push(
                TreeItem::new(schema_id, schema.name.clone())
                    .expanded(open)
                    .children(children),
            );
        }
        if searching && items.is_empty() && only.is_none() {
            items.push(
                TreeItem::new(node_id('n', &[db, "search"]), "No matching tables").disabled(true),
            );
        }
        items
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        // Keep databases and schemas open; their contents reload.
        self.expanded
            .retain(|id| id.starts_with('d') || id.starts_with('s') || id.starts_with('g'));
        self.databases.update(cx, |d, cx| d.refresh(cx));
    }

    /// Reload one schema's tables and objects.
    fn refresh_schema(&mut self, db: &str, schema: &str, cx: &mut Context<Self>) {
        let schema = schema.to_owned();
        self.metadata(db, cx)
            .update(cx, |m, cx| m.refresh_schema(&schema, cx));
    }

    /// "Generate SQL ▸ …": a DML template for a table or view, keyed by the
    /// introspected primary key when the schema has been read.
    fn generate_sql(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        dml: DmlKind,
        cx: &mut Context<Self>,
    ) {
        let Some(driver) = self.databases.read(cx).kind() else {
            return;
        };
        let meta = self.metadata(db, cx);
        let m = meta.read(cx);
        let introspected = match m.objects(schema) {
            Some(ObjectsState::Ready(o)) => o.tables.iter().find(|t| t.name == table).cloned(),
            _ => None,
        };
        let model = introspected.or_else(|| {
            m.catalog()
                .schema(schema)
                .and_then(|s| s.tables.as_ref())
                .and_then(|ts| ts.iter().find(|t| t.name == table))
                .map(catalog_table)
        });
        let Some(model) = model else {
            return;
        };
        let sql = dml_sql(driver, schema, &model, dml);
        cx.emit(ExplorerEvent::Object(ObjectAction::Sql {
            database: (!db.is_empty()).then(|| db.to_owned()),
            title: format!("{} {table}", dml.label()),
            sql,
        }));
    }
}

/// The right-click menu of a tree node (`id` is its node id).
fn object_menu(
    explorer: WeakEntity<Explorer>,
    id: &str,
    mut menu: PopupMenu,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let parts: Vec<String> = id.split(SEP).map(str::to_owned).collect();
    let Some(tag) = parts.first().map(String::as_str) else {
        return menu;
    };
    let db = parts.get(1).cloned().unwrap_or_default();
    let database = (!db.is_empty()).then(|| db.clone());
    let schema = parts.get(2).cloned().unwrap_or_default();
    let name = parts.get(3).cloned().unwrap_or_default();
    let extra = parts.get(4).cloned().filter(|e| !e.is_empty());
    let kind = match tag {
        "t" => Some(ObjectKind::Table),
        "v" => Some(ObjectKind::View),
        "m" => Some(ObjectKind::MaterializedView),
        "f" => Some(ObjectKind::Routine),
        "u" => Some(ObjectKind::Sequence),
        "r" => Some(ObjectKind::Trigger),
        _ => None,
    };
    let emit = {
        let explorer = explorer.clone();
        move |action: ObjectAction| {
            let explorer = explorer.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                let action = action.clone();
                explorer
                    .update(cx, |_, cx| cx.emit(ExplorerEvent::Object(action)))
                    .ok();
            }
        }
    };
    let copy = |text: String| {
        PopupMenuItem::new("Copy name")
            .icon(IconName::Copy)
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
            })
    };
    let refresh = {
        let explorer = explorer.clone();
        let (db, schema) = (db.clone(), schema.clone());
        PopupMenuItem::new("Refresh")
            .icon(IconName::RefreshCw)
            .on_click(move |_, _, cx| {
                explorer
                    .update(cx, |e, cx| e.refresh_schema(&db, &schema, cx))
                    .ok();
            })
    };
    let new_table = PopupMenuItem::new("New table…")
        .icon(IconName::Plus)
        .on_click(emit(ObjectAction::EditTable {
            database: database.clone(),
            schema: schema.clone(),
            table: None,
        }));

    match (tag, kind) {
        ("s", _) => {
            // A schema node is `s␟db␟schema`.
            menu.item(new_table).separator().item(refresh)
        }
        ("g", _) => {
            if name == ObjectKind::Table.key() {
                menu = menu.item(new_table).separator();
            }
            menu.item(refresh)
        }
        ("k" | "c", _) => menu.item(copy(parts.get(4).cloned().unwrap_or_default())),
        (_, Some(kind)) => {
            let target = ObjectRef {
                database: database.clone(),
                schema: schema.clone(),
                kind,
                name: name.clone(),
                extra,
            };
            let relation = matches!(
                kind,
                ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView
            );
            if relation {
                let open = {
                    let explorer = explorer.clone();
                    let (database, schema, table) =
                        (database.clone(), schema.clone(), name.clone());
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        let (database, schema, table) =
                            (database.clone(), schema.clone(), table.clone());
                        explorer
                            .update(cx, |_, cx| {
                                cx.emit(ExplorerEvent::OpenTable {
                                    database,
                                    schema,
                                    table,
                                })
                            })
                            .ok();
                    }
                };
                menu = menu.item(
                    PopupMenuItem::new("Open")
                        .icon(IconName::Table)
                        .on_click(open),
                );
            }
            menu = menu.item(
                PopupMenuItem::new("View DDL")
                    .icon(IconName::FileText)
                    .on_click(emit(ObjectAction::ViewDdl(target.clone()))),
            );
            if relation {
                let templates: &[DmlKind] = if kind == ObjectKind::Table {
                    &DmlKind::ALL
                } else {
                    &[DmlKind::Select]
                };
                let explorer = explorer.clone();
                let (db, schema, table) = (db.clone(), schema.clone(), name.clone());
                menu = menu.submenu("Generate SQL", window, cx, move |mut sub, _, _| {
                    for dml in templates {
                        let dml = *dml;
                        let explorer = explorer.clone();
                        let (db, schema, table) = (db.clone(), schema.clone(), table.clone());
                        sub =
                            sub.item(PopupMenuItem::new(dml.label()).on_click(move |_, _, cx| {
                                explorer
                                    .update(cx, |e, cx| {
                                        e.generate_sql(&db, &schema, &table, dml, cx)
                                    })
                                    .ok();
                            }));
                    }
                    sub
                });
            }
            if relation {
                menu = menu.item(
                    PopupMenuItem::new("Export all rows…")
                        .icon(IconName::Download)
                        .on_click(emit(ObjectAction::Export(target.clone()))),
                );
            }
            menu = menu.separator().item(copy(name.clone()));
            if kind == ObjectKind::Table {
                menu = menu.item(
                    PopupMenuItem::new("Edit table…")
                        .icon(IconName::Pencil)
                        .on_click(emit(ObjectAction::EditTable {
                            database: database.clone(),
                            schema: schema.clone(),
                            table: Some(name.clone()),
                        })),
                );
            }
            if relation {
                menu = menu
                    .item(
                        PopupMenuItem::new("Drop…")
                            .icon(IconName::Trash)
                            .danger()
                            .on_click(emit(ObjectAction::Drop(target))),
                    )
                    .separator()
                    .item(refresh);
            }
            menu
        }
        _ => menu,
    }
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let explorer = cx.entity().downgrade();
        let menu_explorer = explorer.clone();
        let muted = cx.theme().muted_foreground;
        let focus = self.focus.clone();
        let d = self.databases.read(cx);
        // Which tag the focusable top-level rows have.
        let top_tag = if d.multi() { "d" } else { "s" };
        let focused = focus.is_some();
        let meta = d.default_metadata();
        let meta = meta.read(cx);
        let connected = meta.status != MetaStatus::Disconnected;
        let message: Option<SharedString> = match &meta.status {
            MetaStatus::Disconnected => Some("Not connected".into()),
            _ if d.multi() && d.names().is_empty() => Some("Loading databases…".into()),
            _ if d.multi() => None,
            MetaStatus::Loading => Some("Loading schemas…".into()),
            MetaStatus::Failed(e) => Some(format!("Failed to load schemas: {e}").into()),
            MetaStatus::Ready if meta.catalog().schemas.is_empty() => Some("No schemas".into()),
            MetaStatus::Ready => None,
        };

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .pl_3()
                    .pr_1()
                    .py_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(muted)
                    .child(div().flex_1().child("EXPLORER"))
                    .child(
                        Button::new("refresh-metadata")
                            .xsmall()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Reload databases, schemas, tables and columns")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .when(connected, |this| {
                this.child(
                    div().px_2().pb_1().child(
                        Input::new(&self.search)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(muted)),
                    ),
                )
            })
            .when_some(focus.clone(), |this, name| {
                this.child(
                    h_flex()
                        .mx_2()
                        .mb_1()
                        .pl_2()
                        .gap_1()
                        .rounded_md()
                        .bg(cx.theme().primary.opacity(0.1))
                        .text_sm()
                        .child(
                            Icon::new(IconName::Crosshair)
                                .small()
                                .text_color(cx.theme().primary),
                        )
                        .child(div().flex_1().truncate().font_semibold().child(name))
                        .child(
                            Button::new("unfocus")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Show everything again")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_focus(None, window, cx)
                                })),
                        ),
                )
            })
            .when_some(message, |this, msg| {
                this.child(div().px_3().py_1().text_sm().text_color(muted).child(msg))
            })
            .child(
                div().flex_1().min_h_0().child(
                    tree(&self.tree, move |ix, entry, selected, _, cx| {
                        let item = entry.item();
                        let id = item.id.to_string();
                        let parts: Vec<&str> = id.split(SEP).collect();
                        let tag = parts.first().copied().unwrap_or_default();
                        let icon = match tag {
                            "d" => Some(IconName::Server),
                            "s" => Some(IconName::Database),
                            "t" => Some(IconName::Table),
                            "v" => Some(IconName::Eye),
                            "m" => Some(IconName::Layers),
                            "f" => Some(IconName::Braces),
                            "u" => Some(IconName::Hash),
                            "r" => Some(IconName::Zap),
                            "g" => Some(IconName::FolderClosed),
                            "k" => Some(IconName::KeyRound),
                            "c" => Some(IconName::Columns3),
                            _ => None,
                        };
                        let target = match parts.as_slice() {
                            ["t" | "v" | "m", db, schema, table] => Some((
                                (!db.is_empty()).then(|| db.to_string()),
                                schema.to_string(),
                                table.to_string(),
                            )),
                            _ => None,
                        };
                        let explorer = explorer.clone();
                        // Top-level databases (or schemas) can be focused.
                        let focus_target = (!focused && entry.depth() == 0 && tag == top_tag)
                            .then(|| parts.last().map(|p| p.to_string()))
                            .flatten();
                        let focus_explorer = explorer.clone();

                        ListItem::new(ix)
                            .group("explorer-row")
                            .selected(selected)
                            .pl(px(12.) + px(16.) * entry.depth() as f32)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_sm()
                                    .when(entry.is_disabled(), |this| {
                                        this.text_color(cx.theme().muted_foreground)
                                    })
                                    .when_some(icon, |this, icon| {
                                        this.child(
                                            Icon::new(icon)
                                                .small()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                    })
                                    .child(div().flex_1().truncate().child(item.label.clone()))
                                    .when_some(focus_target, |this, name| {
                                        this.child(
                                            div()
                                                .invisible()
                                                .group_hover("explorer-row", |s| s.visible())
                                                .child(
                                                    Button::new(("focus", ix))
                                                        .xsmall()
                                                        .ghost()
                                                        .icon(IconName::Crosshair)
                                                        .tooltip("Focus: work in this one only")
                                                        .on_click(move |_, window, cx| {
                                                            cx.stop_propagation();
                                                            focus_explorer
                                                                .update(cx, |e, cx| {
                                                                    e.set_focus(
                                                                        Some(name.clone()),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                })
                                                                .ok();
                                                        }),
                                                ),
                                        )
                                    }),
                            )
                            .on_click(move |event, _, cx| {
                                if event.click_count() < 2 {
                                    return;
                                }
                                if let Some((database, schema, table)) = target.clone() {
                                    explorer
                                        .update(cx, |_, cx| {
                                            cx.emit(ExplorerEvent::OpenTable {
                                                database,
                                                schema,
                                                table,
                                            })
                                        })
                                        .ok();
                                }
                            })
                    })
                    .context_menu(move |_, entry, menu, window, cx| {
                        object_menu(menu_explorer.clone(), &entry.item().id, menu, window, cx)
                    }),
                ),
            )
    }
}
