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
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use tabula_core::DriverKind;
use tabula_sql::TableMeta;

use crate::databases::Databases;
use crate::metadata::{MetaStatus, Metadata};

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
}

/// Schemas a table search does not load on its own.
const SYSTEM_SCHEMAS: [&str; 4] = [
    "pg_catalog",
    "information_schema",
    "mysql",
    "performance_schema",
];

fn is_system_schema(name: &str) -> bool {
    SYSTEM_SCHEMAS.contains(&name) || name.starts_with("pg_toast") || name.starts_with("pg_temp")
}

pub struct Explorer {
    tree: Entity<TreeState>,
    databases: Entity<Databases>,
    /// Ids of expanded database, schema and table nodes.
    expanded: HashSet<String>,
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
                let schema = schema.to_owned();
                self.metadata(db, cx)
                    .update(cx, |m, cx| m.ensure_schema(&schema, cx));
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
        let mut reload: Vec<(Entity<Metadata>, String)> = Vec::new();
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
        for (meta, schema) in reload {
            meta.update(cx, |m, cx| m.ensure_schema(&schema, cx));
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
        let placeholder = |id: String| vec![TreeItem::new(id, "…").disabled(true)];
        tables
            .iter()
            .filter(|t| query.is_empty() || t.name.to_lowercase().contains(query))
            .map(|t| {
                let tag = if t.view { 'v' } else { 't' };
                let id = node_id(tag, &[db, schema, &t.name]);
                let open = self.expanded.contains(&id);
                let columns: Vec<TreeItem> = if t.columns.is_empty() {
                    Vec::new()
                } else if !open {
                    placeholder(node_id('q', &[db, schema, &t.name]))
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
        reload: &mut Vec<(Entity<Metadata>, String)>,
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
            if wanted && schema.tables.is_none() && !m.is_loading(s) && m.error(s).is_none() {
                reload.push((meta.clone(), s.to_owned()));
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
            .retain(|id| id.starts_with('d') || id.starts_with('s'));
        self.databases.update(cx, |d, cx| d.refresh(cx));
    }
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let explorer = cx.entity().downgrade();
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
            .child(div().flex_1().min_h_0().child(tree(
                &self.tree,
                move |ix, entry, selected, _, cx| {
                    let item = entry.item();
                    let id = item.id.to_string();
                    let parts: Vec<&str> = id.split(SEP).collect();
                    let tag = parts.first().copied().unwrap_or_default();
                    let icon = match tag {
                        "d" => Some(IconName::Server),
                        "s" => Some(IconName::Database),
                        "t" => Some(IconName::Table),
                        "v" => Some(IconName::Eye),
                        "k" => Some(IconName::KeyRound),
                        "c" => Some(IconName::Columns3),
                        _ => None,
                    };
                    let target = match parts.as_slice() {
                        ["t" | "v", db, schema, table] => Some((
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
                },
            )))
    }
}
