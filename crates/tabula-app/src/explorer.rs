//! Left panel: databases, schemas, tables and columns of the active
//! connection, read from the metadata caches.
//!
//! When the connection has several databases (PostgreSQL with "show all",
//! MySQL), the tree is focused on one of them: the database of the active
//! console. Picking another one in the picker at the top switches the
//! console, and switching the console moves the focus, so the explorer, the
//! console and the AI assistant always work in the same database. "All
//! databases" shows every one of them until the console changes.
//!
//! The search box finds databases, schemas, tables and views. In the
//! focused database it loads the schemas it needs; other databases are only
//! searched in what is already cached (no session is opened for a search).
//! `schema.table` narrows both parts.
//!
//! A schema's objects are fetched the first time it is expanded (the
//! current schema right after connecting). Only expanded nodes get real
//! children, so huge servers stay cheap to rebuild.

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use tabula_sql::TableMeta;

use crate::connection_manager::Choice;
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
    /// The user picked a database to work in (the active console follows).
    Focus(String),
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

type DatabaseSelect = SelectState<Vec<Choice<Option<String>>>>;

pub(crate) fn is_system_schema(name: &str) -> bool {
    SYSTEM_SCHEMAS.contains(&name) || name.starts_with("pg_toast") || name.starts_with("pg_temp")
}

/// What the search box matches. `schema.table` matches the two parts
/// separately; anything else matches database, schema and table names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Matcher {
    query: String,
    /// `(schema part, table part)` of a dotted query.
    dotted: Option<(String, String)>,
}

impl Matcher {
    fn new(text: &str) -> Self {
        let query = text.trim().to_lowercase();
        let dotted = query
            .rsplit_once('.')
            .map(|(s, t)| (s.trim().to_owned(), t.trim().to_owned()));
        Self { query, dotted }
    }

    fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    /// A database or schema name (never matched by a dotted query).
    fn container(&self, name: &str) -> bool {
        self.dotted.is_none() && name.to_lowercase().contains(&self.query)
    }

    fn table(&self, schema: &str, table: &str) -> bool {
        let table = table.to_lowercase();
        match &self.dotted {
            Some((s, t)) => {
                schema.to_lowercase().contains(s.as_str()) && table.contains(t.as_str())
            }
            None => table.contains(&self.query),
        }
    }
}

/// What Enter in the search box acts on: the first match in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hit {
    Table {
        database: Option<String>,
        schema: String,
        table: String,
    },
    Database(String),
}

/// The first table or database row in `items`, depth first.
fn first_hit(items: &[TreeItem]) -> Option<Hit> {
    for item in items {
        let id = item.id.to_string();
        let parts: Vec<&str> = id.split(SEP).collect();
        match parts.as_slice() {
            ["t" | "v" | "m", db, schema, table] => {
                return Some(Hit::Table {
                    database: (!db.is_empty()).then(|| db.to_string()),
                    schema: schema.to_string(),
                    table: table.to_string(),
                });
            }
            ["x", name] => return Some(Hit::Database(name.to_string())),
            _ => {}
        }
        if let Some(hit) = first_hit(&item.children) {
            return Some(hit);
        }
    }
    None
}

pub struct Explorer {
    tree: Entity<TreeState>,
    databases: Entity<Databases>,
    /// Ids of expanded database, schema, group and table nodes.
    expanded: HashSet<String>,
    /// Schemas opened at least once (their Tables group starts open).
    opened_schemas: HashSet<String>,
    /// Databases whose default schema was opened once after focusing.
    auto_opened: HashSet<String>,
    /// The default database was expanded once after connecting.
    auto_expanded: bool,
    /// Metadata caches being observed, by database key.
    watched: HashMap<String, Subscription>,
    search: Entity<InputState>,
    db_select: Entity<DatabaseSelect>,
    /// The database of the active console (`None`: the connection's default).
    follow: Option<String>,
    /// The user picked "All databases".
    show_all: bool,
    /// The picker and the search placeholder need refreshing (done in
    /// `render`, which has the window).
    picker_dirty: bool,
    /// What Enter in the search box opens.
    hit: Option<Hit>,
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
        let db_select =
            cx.new(|cx| SelectState::new(Vec::new(), None, window, cx).searchable(true));
        let subscriptions = vec![
            cx.subscribe_in(
                &search,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.rebuild(cx),
                    InputEvent::PressEnter { .. } => this.open_hit(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &db_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<Option<String>>>>, window, cx| {
                    let SelectEvent::Confirm(Some(choice)) = event else {
                        return;
                    };
                    match choice.clone() {
                        Some(db) => this.pick(db, window, cx),
                        None => {
                            this.show_all = true;
                            this.picker_dirty = true;
                            this.rebuild(cx);
                        }
                    }
                },
            ),
            cx.subscribe_in(&tree, window, |this, _, event, _, cx| match event {
                TreeEvent::Expanded(id) => this.set_expanded(id, true, cx),
                TreeEvent::Collapsed(id) => this.set_expanded(id, false, cx),
            }),
            cx.observe(&databases, |this, _, cx| {
                this.picker_dirty = true;
                this.rebuild(cx)
            }),
        ];
        Self {
            tree,
            databases,
            expanded: HashSet::new(),
            opened_schemas: HashSet::new(),
            auto_opened: HashSet::new(),
            auto_expanded: false,
            watched: HashMap::new(),
            search,
            db_select,
            follow: None,
            show_all: false,
            picker_dirty: true,
            hit: None,
            _subscriptions: subscriptions,
        }
    }

    /// Forget expanded nodes and observed caches (on connect / disconnect).
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.expanded.clear();
        self.opened_schemas.clear();
        self.auto_opened.clear();
        self.watched.clear();
        self.auto_expanded = false;
        self.show_all = false;
        self.picker_dirty = true;
        self.rebuild(cx);
    }

    /// Follow the active console's database (`None`: the default).
    pub fn follow_console(&mut self, database: Option<String>, cx: &mut Context<Self>) {
        if database == self.follow && !self.show_all {
            return;
        }
        self.follow = database;
        self.show_all = false;
        self.picker_dirty = true;
        self.rebuild(cx);
    }

    /// The database the tree is narrowed to: the console's, unless the
    /// user asked for all of them or there is only one.
    pub fn focus(&self, cx: &App) -> Option<String> {
        if self.show_all {
            return None;
        }
        let d = self.databases.read(cx);
        if !d.switchable() {
            return None;
        }
        self.follow
            .clone()
            .or_else(|| d.default_name().map(str::to_owned))
    }

    /// The user picked `database` (picker, focus button or search result).
    fn pick(&mut self, database: String, window: &mut Window, cx: &mut Context<Self>) {
        self.follow = Some(database.clone());
        self.show_all = false;
        self.picker_dirty = true;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        cx.emit(ExplorerEvent::Focus(database));
        self.rebuild(cx);
    }

    /// Enter in the search box: open the first table found, or focus the
    /// first database.
    fn open_hit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.hit.clone() {
            Some(Hit::Table {
                database,
                schema,
                table,
            }) => self.open_table(database, schema, table, window, cx),
            Some(Hit::Database(name)) => self.pick(name, window, cx),
            None => {}
        }
    }

    /// Open a table; one from another database ends the search, since the
    /// focus moves there with it.
    fn open_table(
        &mut self,
        database: Option<String>,
        schema: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let elsewhere = database.is_some() && database != self.focus(cx);
        if elsewhere {
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
            self.rebuild(cx);
        }
        cx.emit(ExplorerEvent::OpenTable {
            database,
            schema,
            table,
        });
    }

    /// Bring the picker's choices, its selection and the search placeholder
    /// up to date.
    fn sync_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_dirty = false;
        let focus = self.focus(cx);
        let d = self.databases.read(cx);
        let mut items = vec![Choice::new(None, "All databases")];
        items.extend(
            d.names()
                .iter()
                .map(|n| Choice::new(Some(n.clone()), n.clone())),
        );
        let single = !d.switchable();
        let selected = if self.show_all { None } else { focus.clone() };
        self.db_select.update(cx, |s, cx| {
            s.set_items(items, window, cx);
            s.set_selected_value(&selected, window, cx);
        });
        let placeholder = match focus {
            Some(name) => format!("Search {name} and other databases…"),
            None if single => "Search schemas and tables…".to_owned(),
            None => "Search databases and tables…".to_owned(),
        };
        self.search
            .update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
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
                self.open_schema(db, schema);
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

    /// Mark a schema node open (its Tables group starts open the first time).
    fn open_schema(&mut self, db: &str, schema: &str) {
        let id = node_id('s', &[db, schema]);
        if self.opened_schemas.insert(id.clone()) {
            self.expanded
                .insert(node_id('g', &[db, schema, ObjectKind::Table.key()]));
        }
        self.expanded.insert(id);
    }

    /// Open `schema` of `db` the first time `key` is focused (the default
    /// schema of a focused PostgreSQL database, a focused MySQL database).
    fn auto_open(&mut self, key: &str, db: &str, schema: Option<String>) {
        if let Some(schema) = schema
            && self.auto_opened.insert(key.to_owned())
        {
            self.open_schema(db, &schema);
        }
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let (multi, single, names, default) = {
            let d = self.databases.read(cx);
            (
                d.multi(),
                !d.switchable(),
                d.names().to_vec(),
                d.default_name().map(str::to_owned),
            )
        };
        let m = Matcher::new(&self.search.read(cx).value());
        let searching = !m.is_empty();
        let focus = self.focus(cx);
        let mut items = Vec::new();
        let mut reload: Vec<Reload> = Vec::new();
        match (multi, focus) {
            // Focused database: its schemas at the top.
            (true, Some(db)) => {
                let meta = self.metadata(&db, cx);
                let default_schema = meta.read(cx).catalog().default_schema.clone();
                self.auto_open(&db, &db, default_schema);
                items = self.schema_nodes(&db, &meta, None, &m, true, &mut reload, cx);
                if searching {
                    let others = self.other_databases(&db, &names, &m, cx);
                    items.extend(others);
                }
            }
            // Focused MySQL database (a schema of the shared catalog): its
            // objects at the top.
            (false, Some(schema)) => {
                let meta = self.databases.read(cx).default_metadata();
                self.watch("", &meta, cx);
                self.auto_open(&schema, "", Some(schema.clone()));
                items = self.schema_nodes("", &meta, Some(&schema), &m, true, &mut reload, cx);
                if searching {
                    let others = self.other_schemas(&meta, &schema, &m, cx);
                    items.extend(others);
                }
            }
            // Every database of a PostgreSQL server.
            (true, None) => {
                // Open the database we are connected to.
                if !self.auto_expanded
                    && let Some(default) = &default
                {
                    self.auto_expanded = true;
                    self.expanded.insert(node_id('d', &[default]));
                }
                for name in &names {
                    let id = node_id('d', &[name]);
                    let label = if Some(name) == default.as_ref() {
                        format!("{name}  (default)")
                    } else {
                        name.clone()
                    };
                    if searching {
                        // Only what is cached: a search opens no session.
                        let found = match self.databases.read(cx).existing(Some(name)) {
                            Some(meta) => {
                                self.schema_nodes(name, &meta, None, &m, false, &mut reload, cx)
                            }
                            None => Vec::new(),
                        };
                        if !found.is_empty() {
                            items.push(TreeItem::new(id, label).expanded(true).children(found));
                        } else if m.container(name) {
                            items.push(TreeItem::new(node_id('x', &[name]), label));
                        }
                        continue;
                    }
                    let open = self.expanded.contains(&id);
                    let children = if !open {
                        vec![TreeItem::new(node_id('p', &[name]), "…").disabled(true)]
                    } else {
                        let meta = self.metadata(name, cx);
                        self.schema_nodes(name, &meta, None, &m, false, &mut reload, cx)
                    };
                    items.push(TreeItem::new(id, label).expanded(open).children(children));
                }
            }
            // One database (its schemas), or every MySQL database.
            (false, None) => {
                let meta = self.databases.read(cx).default_metadata();
                self.watch("", &meta, cx);
                // A search loads the schemas of a single database; with
                // many MySQL databases it only looks at the cached ones.
                items = self.schema_nodes("", &meta, None, &m, single, &mut reload, cx);
            }
        }
        if searching && items.is_empty() {
            let text = format!("Nothing matches “{}”", m.query);
            items.push(TreeItem::new(node_id('n', &["search"]), text).disabled(true));
            // Other databases are searched only once their tables were loaded
            // (rows are one line high, so the hint gets its own row).
            if self.databases.read(cx).switchable() {
                let hint = "Pick a database above to search it";
                items.push(TreeItem::new(node_id('n', &["hint"]), hint).disabled(true));
            }
        }
        self.hit = if searching { first_hit(&items) } else { None };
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

    /// A header row for search results outside the focused database.
    fn others_header(text: &str) -> TreeItem {
        TreeItem::new(node_id('h', &["others"]), text.to_owned()).disabled(true)
    }

    /// Search results in the other databases of a PostgreSQL server: tables
    /// of the ones already cached, and databases whose name matches.
    fn other_databases(
        &mut self,
        focus: &str,
        names: &[String],
        m: &Matcher,
        cx: &mut Context<Self>,
    ) -> Vec<TreeItem> {
        let mut found = Vec::new();
        let mut unused = Vec::new();
        for name in names.iter().filter(|n| n.as_str() != focus) {
            let tables = match self.databases.read(cx).existing(Some(name)) {
                Some(meta) => self.schema_nodes(name, &meta, None, m, false, &mut unused, cx),
                None => Vec::new(),
            };
            if !tables.is_empty() {
                found.push(
                    TreeItem::new(node_id('d', &[name]), name.clone())
                        .expanded(true)
                        .children(tables),
                );
            } else if m.container(name) {
                found.push(TreeItem::new(node_id('x', &[name]), name.clone()));
            }
        }
        if !found.is_empty() {
            found.insert(0, Self::others_header("In other databases"));
        }
        found
    }

    /// Search results in the other MySQL databases (schemas of the shared
    /// catalog): loaded tables that match, and databases whose name does.
    fn other_schemas(
        &self,
        meta: &Entity<Metadata>,
        focus: &str,
        m: &Matcher,
        cx: &App,
    ) -> Vec<TreeItem> {
        let names: HashSet<String> = self.databases.read(cx).names().iter().cloned().collect();
        let catalog = meta.read(cx).catalog();
        let mut found = Vec::new();
        for schema in &catalog.schemas {
            let s = schema.name.as_str();
            if s == focus || !names.contains(s) {
                continue;
            }
            let tables = self.table_nodes("", s, schema.tables.as_deref().unwrap_or(&[]), m);
            if !tables.is_empty() {
                found.push(
                    TreeItem::new(node_id('s', &["", s]), s.to_owned())
                        .expanded(true)
                        .children(tables),
                );
            } else if m.container(s) {
                found.push(TreeItem::new(node_id('x', &[s]), s.to_owned()));
            }
        }
        if !found.is_empty() {
            found.insert(0, Self::others_header("In other databases"));
        }
        found
    }

    /// Table nodes of one schema, those matching `m` when it is set.
    fn table_nodes(
        &self,
        db: &str,
        schema: &str,
        tables: &[TableMeta],
        m: &Matcher,
    ) -> Vec<TreeItem> {
        tables
            .iter()
            .filter(|t| m.is_empty() || m.table(schema, &t.name))
            .map(|t| self.table_node(db, schema, t, if t.view { 'v' } else { 't' }))
            .collect()
    }

    /// Schema nodes of one database (`db` = "" for the default). With
    /// `only` the contents of that schema are returned instead.
    ///
    /// While searching, a schema is kept when its name matches (as is) or
    /// when some of its tables do (open, with just those tables). `load`
    /// lets the search load the schemas it has not read yet.
    #[allow(clippy::too_many_arguments)]
    fn schema_nodes(
        &self,
        db: &str,
        meta: &Entity<Metadata>,
        only: Option<&str>,
        m: &Matcher,
        load: bool,
        reload: &mut Vec<Reload>,
        cx: &App,
    ) -> Vec<TreeItem> {
        let meta_state = meta.read(cx);
        let placeholder = |id: String| vec![TreeItem::new(id, "…").disabled(true)];
        let searching = !m.is_empty();
        match &meta_state.status {
            MetaStatus::Disconnected => return Vec::new(),
            MetaStatus::Loading if meta_state.catalog().schemas.is_empty() => {
                if searching && !load {
                    return Vec::new();
                }
                return vec![TreeItem::new(node_id('l', &[db]), "Loading…").disabled(true)];
            }
            MetaStatus::Failed(_) if db.is_empty() || searching => return Vec::new(),
            MetaStatus::Failed(e) => {
                return vec![
                    TreeItem::new(node_id('e', &[db]), format!("Error: {e}")).disabled(true),
                ];
            }
            _ => {}
        }
        let catalog = meta_state.catalog();
        let mut items = Vec::new();
        for schema in &catalog.schemas {
            let s = schema.name.as_str();
            if only.is_some_and(|o| o != s) {
                continue;
            }
            if only.is_none() && is_system_schema(s) {
                continue; // system schemas stay out of the tree
            }
            let schema_id = node_id('s', &[db, s]);
            let expanded = self.expanded.contains(&schema_id) || only.is_some();
            // A matching schema name keeps the schema as it is.
            let name_hit = searching && only.is_none() && m.container(s);
            let search_tables = searching && !name_hit;
            let wanted = expanded || (search_tables && load);
            let want_objects = expanded && !search_tables && meta_state.objects(s).is_none();
            if want_objects
                || (wanted
                    && schema.tables.is_none()
                    && !meta_state.is_loading(s)
                    && meta_state.error(s).is_none())
            {
                reload.push((meta.clone(), s.to_owned(), want_objects));
            }
            let children: Vec<TreeItem> = if search_tables {
                match &schema.tables {
                    Some(tables) => {
                        let nodes = self.table_nodes(db, s, tables, m);
                        if nodes.is_empty() && only.is_none() {
                            continue;
                        }
                        nodes
                    }
                    // Still loading for this search.
                    None if load && meta_state.error(s).is_none() => {
                        vec![TreeItem::new(node_id('l', &[db, s]), "Loading…").disabled(true)]
                    }
                    None => continue,
                }
            } else if !expanded {
                placeholder(node_id('p', &[db, s]))
            } else if let Some(e) = meta_state.error(s) {
                vec![TreeItem::new(node_id('e', &[db, s]), format!("Error: {e}")).disabled(true)]
            } else {
                match &schema.tables {
                    None => {
                        vec![TreeItem::new(node_id('l', &[db, s]), "Loading…").disabled(true)]
                    }
                    Some(tables) => self.group_nodes(db, s, tables, meta_state.objects(s), cx),
                }
            };
            if only.is_some() {
                return children;
            }
            let open = expanded || search_tables;
            items.push(
                TreeItem::new(schema_id, schema.name.clone())
                    .expanded(open)
                    .children(children),
            );
        }
        items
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.picker_dirty {
            self.sync_picker(window, cx);
        }
        let explorer = cx.entity().downgrade();
        let menu_explorer = explorer.clone();
        let muted = cx.theme().muted_foreground;
        let focused = self.focus(cx).is_some();
        let d = self.databases.read(cx);
        let switchable = d.switchable();
        // Which tag the focusable top-level rows have.
        let top_tag = if d.multi() { "d" } else { "s" };
        let meta = d.default_metadata();
        let meta = meta.read(cx);
        let connected = meta.status != MetaStatus::Disconnected;
        let message: Option<SharedString> = match &meta.status {
            MetaStatus::Disconnected => {
                Some("Not connected. Pick a connection in the toolbar.".into())
            }
            _ if d.multi() && d.names().is_empty() => Some("Loading databases…".into()),
            _ if d.multi() => None,
            MetaStatus::Loading => Some("Loading schemas…".into()),
            MetaStatus::Failed(e) => Some(format!("Failed to load schemas: {e}").into()),
            MetaStatus::Ready if meta.catalog().schemas.is_empty() => {
                Some("This database has no schemas yet.".into())
            }
            MetaStatus::Ready => None,
        };

        v_flex()
            .size_full()
            .min_w_0()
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
            .when(connected && switchable, |this| {
                this.child(
                    h_flex()
                        .px_2()
                        .pb_1()
                        .gap_1()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Crosshair)
                                .small()
                                .text_color(if focused { cx.theme().primary } else { muted }),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                Select::new(&self.db_select)
                                    .small()
                                    .placeholder("All databases")
                                    .search_placeholder("Find a database…"),
                            ),
                        ),
                )
            })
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
                            "x" if top_tag == "d" => Some(IconName::Server),
                            "s" | "x" => Some(IconName::Database),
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
                        // A database found by the search: one click focuses it.
                        let jump = match parts.as_slice() {
                            ["x", name] => Some(name.to_string()),
                            _ => None,
                        };
                        let explorer = explorer.clone();
                        // Top-level databases can be focused (all-databases view).
                        let focus_target =
                            (switchable && !focused && entry.depth() == 0 && tag == top_tag)
                                .then(|| parts.last().map(|p| p.to_string()))
                                .flatten();
                        let focus_explorer = explorer.clone();
                        let header = tag == "h";

                        // Tables, views and materialized views open on double
                        // click; one click only selects them. Their columns and
                        // keys unfold from the chevron (or the Right key).
                        let relation = matches!(tag, "t" | "v" | "m");
                        let unfold = (relation && entry.is_folder())
                            .then(|| (id.clone(), entry.is_expanded()));
                        let select_explorer = explorer.clone();
                        let unfold_explorer = explorer.clone();
                        ListItem::new(ix)
                            .group("explorer-row")
                            .selected(selected)
                            .pl(px(12.) + px(16.) * entry.depth() as f32
                                - if relation { px(16.) } else { px(0.) })
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .text_sm()
                                    .when(entry.is_disabled(), |this| {
                                        this.text_color(cx.theme().muted_foreground)
                                    })
                                    .when(header, |this| this.mt_2().text_xs().font_semibold())
                                    .when(relation, |this| {
                                        this.child(
                                            div()
                                                .id(("unfold", ix))
                                                .w(px(14.))
                                                .flex_shrink_0()
                                                .when_some(unfold.clone(), |this, (id, open)| {
                                                    this.cursor_pointer()
                                                        .child(
                                                            Icon::new(if open {
                                                                IconName::ChevronDown
                                                            } else {
                                                                IconName::ChevronRight
                                                            })
                                                            .xsmall()
                                                            .text_color(cx.theme().muted_foreground),
                                                        )
                                                        .on_click(move |_, _, cx| {
                                                            cx.stop_propagation();
                                                            unfold_explorer
                                                                .update(cx, |e, cx| {
                                                                    e.set_expanded(&id, !open, cx)
                                                                })
                                                                .ok();
                                                        })
                                                }),
                                        )
                                    })
                                    .when_some(icon, |this, icon| {
                                        this.child(
                                            Icon::new(icon)
                                                .small()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(item.label.clone()),
                                    )
                                    .when(jump.is_some(), |this| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child("Focus →"),
                                        )
                                    })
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
                                                        .tooltip("Work in this database")
                                                        .on_click(move |_, window, cx| {
                                                            cx.stop_propagation();
                                                            focus_explorer
                                                                .update(cx, |e, cx| {
                                                                    e.pick(name.clone(), window, cx)
                                                                })
                                                                .ok();
                                                        }),
                                                ),
                                        )
                                    }),
                            )
                            .on_click(move |event, window, cx| {
                                if let Some(name) = jump.clone() {
                                    explorer.update(cx, |e, cx| e.pick(name, window, cx)).ok();
                                    return;
                                }
                                if relation {
                                    // Keep the tree from folding the row open.
                                    cx.stop_propagation();
                                    select_explorer
                                        .update(cx, |e, cx| {
                                            e.tree.update(cx, |t, cx| {
                                                t.set_selected_index(Some(ix), cx)
                                            })
                                        })
                                        .ok();
                                }
                                if event.click_count() < 2 {
                                    return;
                                }
                                if let Some((database, schema, table)) = target.clone() {
                                    explorer
                                        .update(cx, |e, cx| {
                                            e.open_table(database, schema, table, window, cx)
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

#[cfg(test)]
mod tests {
    use super::{Explorer, Hit, Matcher, TreeItem, first_hit, node_id};

    #[test]
    fn plain_query_matches_every_name() {
        let m = Matcher::new("  Order ");
        assert!(m.container("orders_archive"));
        assert!(m.table("public", "ORDER_items"));
        assert!(!m.table("orders", "customers"));
        assert!(Matcher::new("").is_empty());
    }

    #[test]
    fn dotted_query_matches_schema_and_table_parts() {
        let m = Matcher::new("bill.inv");
        assert!(m.table("billing", "invoices"));
        assert!(!m.table("public", "invoices"));
        assert!(!m.container("billing"), "a dotted query looks for tables");
        // "public." lists every table of the schema.
        assert!(Matcher::new("public.").table("public", "users"));
    }

    #[test]
    fn enter_opens_the_first_table_or_database() {
        let table = TreeItem::new(node_id('t', &["shop", "public", "orders"]), "orders");
        let schema =
            TreeItem::new(node_id('s', &["shop", "public"]), "public").children(vec![table]);
        let jump = TreeItem::new(node_id('x', &["orders_archive"]), "orders_archive");
        assert_eq!(
            first_hit(&[schema.clone(), jump.clone()]),
            Some(Hit::Table {
                database: Some("shop".into()),
                schema: "public".into(),
                table: "orders".into(),
            })
        );
        assert_eq!(
            first_hit(&[jump]),
            Some(Hit::Database("orders_archive".into()))
        );
        let header = Explorer::others_header("In other databases");
        assert_eq!(first_hit(&[header]), None);
    }
}
